//! The holepunch session (holepunch.c) on tokio, step for step: `create` (push channel through the
//! Oviora relay, PSN session, both members joined), `create_offer` (our candidates: LAN address, STUN
//! with the NAT's port allocation, port guesses), `start` (ask the PS5 to join, customData1), and
//! `punch_hole` for the control and then the data connection (OFFER/RESULT/ACCEPT over PSN session
//! messages, then the 88-byte request/response exchange with the console's candidates).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oviora_platform::PsnRelayClient;
use oviora_platform::service::RelayHttpError;
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use super::direct::DirectPsn;
use super::msg::{self, Action, Candidate, CandidateType, ConnRequest, SessionMessage};
use super::net;
use super::notify::{self, NotificationQueue, WaitError};
use super::stun;

pub const SESSION_CREATION_TIMEOUT: Duration = Duration::from_secs(30);
pub const SESSION_START_TIMEOUT: Duration = Duration::from_secs(30);
pub const SESSION_DELETION_TIMEOUT: Duration = Duration::from_secs(3);
pub const SESSION_START_JOIN_TIMEOUT: Duration = Duration::from_secs(60);
pub const DATA_OFFER_WAIT_ROUNDS: u32 = 3;
pub const SELECT_CANDIDATE_TIMEOUT: Duration = Duration::from_millis(500);
pub const SELECT_CANDIDATE_TRIES: u32 = 20;
pub const SELECT_CANDIDATE_CONNECTION: Duration = Duration::from_secs(5);
pub const RANDOM_ALLOCATION_GUESSES: usize = 75;
pub const RANDOM_ALLOCATION_SOCKS: usize = 250;
pub const WAIT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
pub const EXTRA_CANDIDATE_ADDRESSES: usize = 3;
const MSG_TYPE_REQ: u32 = 0x0600_0000;
const MSG_TYPE_RESP: u32 = 0x0700_0000;

const ST_WS_OPEN: u32 = 1 << 1;
const ST_CREATED: u32 = 1 << 2;
const ST_CLIENT_JOINED: u32 = 1 << 4;
const ST_DATA_SENT: u32 = 1 << 5;
const ST_CONSOLE_JOINED: u32 = 1 << 6;
const ST_CUSTOMDATA1: u32 = 1 << 7;
const ST_CTRL_OFFER_RECEIVED: u32 = 1 << 8;
const ST_CTRL_ESTABLISHED: u32 = 1 << 12;
const ST_DATA_OFFER_RECEIVED: u32 = 1 << 13;
const ST_DATA_ESTABLISHED: u32 = 1 << 17;
const ST_DELETED: u32 = 1 << 18;
const ST_WS_FAILED: u32 = 1 << 19;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortType {
    Ctrl,
    Data,
}

/// How a step failed (the ChiakiErrorCode the C code returns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HpError {
    Canceled,
    Timeout,
    HostDown,
    HostUnreach,
    HttpNonOk(i32),
    Network(String),
    /// The Oviora server refused, in its own words (for the user).
    Refused(String),
    Unknown(String),
}

impl std::fmt::Display for HpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl From<WaitError> for HpError {
    fn from(e: WaitError) -> Self {
        match e {
            WaitError::Timeout => HpError::Timeout,
            WaitError::Canceled => HpError::Canceled,
        }
    }
}

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Where the PSN requests and push notifications go.
pub enum Transport {
    /// A friend's PS5: the Oviora server makes the requests with the owner's token.
    Relay(PsnRelayClient),
    /// The user's own PS5: straight to Sony with the token the lease gave.
    Direct(DirectPsn),
}

impl Transport {
    async fn http(&self, op: &str, sid: Option<&str>, body: Option<&str>) -> Result<(i32, String), RelayHttpError> {
        match self {
            Self::Relay(r) => r.http(op, sid, body).await,
            Self::Direct(d) => d.http(op, sid, body).await.ok_or_else(|| RelayHttpError::Unreached("Sony".into())),
        }
    }
}

/// What the PSN registration needs (`chiaki_get_regist_info`).
#[derive(Debug, Clone)]
pub struct RegistInfo {
    pub data1: [u8; 16],
    pub data2: [u8; 16],
    pub custom_data1: [u8; 16],
    pub regist_local_ip: String,
}

/// State shared with the push task (state bits, the ids it needs to ACK OFFERs on its own).
struct Shared {
    state: u32,
    ws_open: bool,
    session_id: String,
    account_id: i64,
    console_uid: [u8; 32],
}

pub struct HolepunchSession {
    psn: Arc<Transport>,
    queue: Arc<NotificationQueue>,
    shared: Arc<Mutex<Shared>>,
    state_changed: Arc<tokio::sync::Notify>,
    relay_task: Option<JoinHandle<()>>,
    relay_stop: Arc<tokio::sync::Notify>,
    log: LogFn,

    pushctx_id: String,
    pub online_id: String,
    sid_local: u16,
    sid_console: u16,
    hashed_id_local: [u8; 20],
    hashed_id_console: [u8; 20],
    local_req_id: u16,
    local_port_ctrl: u16,
    local_port_data: u16,
    pub stun_allocation_increment: i32,
    pub stun_random_allocation: bool,
    pub force_port_guessing: bool,
    port_guessing_count: usize,
    port_guessing_socks: usize,
    data1: [u8; 16],
    data2: [u8; 16],
    custom_data1: [u8; 16],
    client_local_ip: String,
    pub ps_ip: String,
    pub ctrl_port: u16,

    local_candidates: Vec<Candidate>,
    our_offer: Option<SessionMessage>,
    ipv4_sock: Option<Arc<UdpSocket>>,
    pub ctrl_sock: Option<Arc<UdpSocket>>,
    pub data_sock: Option<Arc<UdpSocket>>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    let _ = getrandom::fill(&mut b);
    b
}

impl HolepunchSession {
    /// `chiaki_holepunch_session_init` in relay mode.
    pub fn new(transport: Transport, log: LogFn) -> Self {
        let r: [u8; 4] = random();
        Self {
            psn: Arc::new(transport),
            queue: Arc::new(NotificationQueue::default()),
            shared: Arc::new(Mutex::new(Shared {
                state: 1,
                ws_open: false,
                session_id: String::new(),
                account_id: 0,
                console_uid: [0; 32],
            })),
            state_changed: Arc::new(tokio::sync::Notify::new()),
            relay_task: None,
            relay_stop: Arc::new(tokio::sync::Notify::new()),
            log,
            pushctx_id: msg::random_uuidv4(&random::<16>()),
            online_id: String::new(),
            sid_local: u32::from_ne_bytes(r) as u16,
            sid_console: 0,
            hashed_id_local: random(),
            hashed_id_console: [0; 20],
            local_req_id: 1,
            local_port_ctrl: 0,
            local_port_data: 0,
            stun_allocation_increment: -1,
            stun_random_allocation: false,
            force_port_guessing: false,
            port_guessing_count: RANDOM_ALLOCATION_GUESSES,
            port_guessing_socks: RANDOM_ALLOCATION_SOCKS,
            data1: random(),
            data2: random(),
            custom_data1: [0; 16],
            client_local_ip: String::new(),
            ps_ip: String::new(),
            ctrl_port: 0,
            local_candidates: Vec::new(),
            our_offer: None,
            ipv4_sock: None,
            ctrl_sock: None,
            data_sock: None,
        }
    }

    fn log(&self, s: &str) {
        (self.log)(s);
    }
    fn state(&self) -> u32 {
        self.shared.lock().unwrap().state
    }
    fn set_state(&self, bit: u32) {
        self.shared.lock().unwrap().state |= bit;
    }
    fn session_id(&self) -> String {
        self.shared.lock().unwrap().session_id.clone()
    }
    fn account_id(&self) -> i64 {
        self.shared.lock().unwrap().account_id
    }
    fn console_uid(&self) -> [u8; 32] {
        self.shared.lock().unwrap().console_uid
    }

    /// `chiaki_holepunch_main_thread_cancel`.
    pub fn cancel(&self) {
        self.queue.cancel();
        self.state_changed.notify_waiters();
    }

    pub fn regist_info(&self) -> RegistInfo {
        RegistInfo {
            data1: self.data1,
            data2: self.data2,
            custom_data1: self.custom_data1,
            regist_local_ip: self.client_local_ip.clone(),
        }
    }

    fn check_cancel(&self) -> Result<(), HpError> {
        if self.queue.take_cancel() { Err(HpError::Canceled) } else { Ok(()) }
    }

    async fn psn(&self, op: &str, body: Option<&str>) -> Result<String, HpError> {
        psn_perform(&self.psn, &self.session_id(), op, body, &self.log).await
    }

    // ---- create (chiaki_holepunch_session_create)

    pub async fn create(&mut self) -> Result<(), HpError> {
        self.start_relay_task();
        // Wait for the push channel to open (or fail)
        let deadline = tokio::time::Instant::now() + SESSION_CREATION_TIMEOUT;
        let changed = self.state_changed.clone();
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let st = self.state();
            if st & (ST_WS_OPEN | ST_WS_FAILED) != 0 {
                break;
            }
            if self.queue.take_cancel() {
                return Err(HpError::Canceled);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                self.log("create: timed out waiting for the push notification channel to open");
                self.stop_relay_task().await;
                return Err(HpError::Timeout);
            }
        }
        self.check_cancel()?;
        if self.state() & ST_WS_OPEN == 0 {
            self.log("create: push notification channel failed to open");
            return Err(HpError::Network("push channel".into()));
        }
        // http_create_session
        let body = msg::session_create_json(&self.pushctx_id);
        let resp = self.psn("create", Some(&body)).await?;
        let json: Value = serde_json::from_str(&resp).map_err(|_| HpError::Unknown("create json".into()))?;
        let sid = json.pointer("/remotePlaySessions/0/sessionId").and_then(Value::as_str);
        let acc = json.pointer("/remotePlaySessions/0/members/0/accountId");
        let account_id = match acc {
            Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
            _ => return Err(HpError::Unknown("create: no accountId".into())),
        };
        let Some(sid) = sid.filter(|s| s.len() == 36) else {
            return Err(HpError::Unknown("create: sessionId is not a UUIDv4".into()));
        };
        {
            let mut s = self.shared.lock().unwrap();
            s.session_id = sid.to_owned();
            s.account_id = account_id;
        }
        self.check_cancel()?;
        let mut finished = false;
        while !finished {
            let n = self
                .queue
                .wait(notify::SESSION_CREATED | notify::MEMBER_CREATED, SESSION_CREATION_TIMEOUT)
                .await
                .inspect_err(|e| self.log(&format!("create: waiting for creation notifications: {e:?}")))?;
            if n.kind == notify::SESSION_CREATED {
                self.set_state(ST_CREATED);
                match n.json.pointer("/to/onlineId").and_then(Value::as_str) {
                    Some(o) => self.online_id = o.to_owned(),
                    None => {
                        self.queue.clear(n.id);
                        return Err(HpError::Unknown("create: no onlineId".into()));
                    }
                }
            } else {
                self.set_state(ST_CLIENT_JOINED);
            }
            self.queue.clear(n.id);
            self.check_cancel()?;
            let _ = self.psn("view", None).await;
            let st = self.state();
            finished = st & ST_CREATED != 0 && st & ST_CLIENT_JOINED != 0;
        }
        Ok(())
    }

    // ---- create_offer (holepunch_session_create_offer)

    pub async fn create_offer(&mut self) -> Result<(), HpError> {
        self.our_offer = None;
        self.local_candidates.clear();
        let sock = net::udp_socket("0.0.0.0:0".parse().unwrap(), None).map_err(|e| HpError::Unknown(e.to_string()))?;
        let local_port = sock.local_addr().map_err(|e| HpError::Unknown(e.to_string()))?.port();
        let sock = Arc::new(sock);
        self.ipv4_sock = Some(sock.clone());
        let req_id = self.local_req_id;
        self.local_req_id = self.local_req_id.wrapping_add(1);
        if self.local_port_ctrl == 0 {
            self.local_port_ctrl = local_port;
        } else {
            self.local_port_data = local_port;
        }
        // No UPnP gateway (the Rust app has no miniupnpc): the LAN address, then STUN
        let mut local = Candidate::new(CandidateType::Local);
        local.addr_mapped = "0.0.0.0".into();
        local.port = local_port;
        local.addr = net::local_ipv4().map(|a| a.to_string()).unwrap_or_default();
        self.client_local_ip = local.addr.clone();
        let mut remote = Candidate::new(CandidateType::Static);
        let mut stun_c = Candidate::new(CandidateType::Stun);
        stun_c.addr_mapped = "0.0.0.0".into();

        let mut candidates: Vec<Candidate>;
        let stun_res = stun::external_address(&sock, &mut self.stun_allocation_increment, &mut self.stun_random_allocation, &self.log).await;
        let have_addr = stun_res.is_some();
        if let Some((addr, port)) = stun_res {
            stun_c.addr = addr.clone();
            stun_c.port = port;
            remote.addr = addr;
            let stun_port = port;
            if self.stun_allocation_increment != 0 {
                if !self.stun_random_allocation {
                    candidates = Vec::with_capacity(10);
                    let mut port_check: i32 = stun_c.port as i32;
                    for _ in 0..8 {
                        let mut c = Candidate::new(CandidateType::Stun);
                        c.addr_mapped = "0.0.0.0".into();
                        c.addr = stun_c.addr.clone();
                        let tmp = port_check;
                        port_check += self.stun_allocation_increment;
                        if port_check < 1024 && tmp > 1024 {
                            port_check = 65535 - (1024 - port_check);
                        } else if port_check < 1 {
                            port_check += 65535;
                        } else if port_check > 65535 {
                            port_check = port_check - 65535 + 1024;
                        }
                        c.port = port_check as u16;
                        candidates.push(c);
                    }
                    candidates.push(remote.clone());
                    candidates.push(local.clone());
                } else {
                    candidates = guesses(&stun_c, self.port_guessing_count);
                    self.log(&format!("Initiating random allocation guesses with {} guesses", self.port_guessing_count));
                    candidates.push(remote.clone());
                    candidates.push(local.clone());
                }
            } else if local_port == stun_port {
                candidates = vec![remote.clone(), local.clone()];
            } else if self.force_port_guessing {
                self.stun_random_allocation = true;
                self.stun_allocation_increment = 1;
                candidates = guesses(&stun_c, self.port_guessing_count);
                candidates.push(remote.clone());
                candidates.push(local.clone());
            } else {
                candidates = vec![stun_c.clone(), remote.clone(), local.clone()];
            }
        } else {
            self.log("create_offer: could not get the remote address from STUN");
            candidates = vec![remote.clone(), local.clone()];
        }
        if !have_addr {
            self.ipv4_sock = None;
            return Err(HpError::Unknown("create_offer: could not get remote address".into()));
        }
        // The static candidate is our external address with the local port
        let ri = candidates.len() - 2;
        candidates[ri].addr_mapped = "0.0.0.0".into();
        candidates[ri].port = local_port;
        candidates[ri].port_mapped = 0;
        let local_c = candidates[candidates.len() - 1].clone();
        self.local_candidates = vec![local_c, candidates[0].clone()];
        self.our_offer = Some(SessionMessage {
            action: Action::Offer,
            req_id,
            error: 0,
            conn_request: Some(ConnRequest {
                sid: self.sid_local as u32,
                peer_sid: self.sid_console as u32,
                skey: [0; 16],
                nat_type: 2,
                candidates,
                default_route_mac: [0; 6],
                local_hashed_id: self.hashed_id_local,
            }),
        });
        Ok(())
    }

    // ---- start (chiaki_holepunch_session_start, PS5)

    pub async fn start(&mut self, duid: &[u8; 32]) -> Result<(), HpError> {
        if self.state() & ST_CREATED == 0 {
            return Err(HpError::Unknown("start: session not created".into()));
        }
        self.check_cancel()?;
        self.shared.lock().unwrap().console_uid = *duid;
        let body = msg::session_start_envelope(self.account_id(), &self.session_id(), &self.data1, &self.data2, duid, true);
        self.psn("command", Some(&body)).await?;
        self.set_state(ST_DATA_SENT);
        self.check_cancel()?;
        let mut finished = false;
        while !finished {
            let n = match self.queue.wait(notify::MEMBER_CREATED | notify::CUSTOM_DATA1_UPDATED, SESSION_START_JOIN_TIMEOUT).await {
                Ok(n) => n,
                Err(WaitError::Timeout) => {
                    self.log("start: timed out waiting for the console to join");
                    return Err(HpError::HostDown);
                }
                Err(WaitError::Canceled) => return Err(HpError::Canceled),
            };
            if n.kind == notify::MEMBER_CREATED {
                let d = n.json.pointer("/body/data/members/0/deviceUniqueId").and_then(Value::as_str).unwrap_or("");
                let mut b = [0u8; 32];
                if d.len() != 64 || !msg::hex_to_bytes(d, &mut b) || b != *duid {
                    self.queue.clear(n.id);
                    return Err(HpError::Unknown("start: session does not contain the console".into()));
                }
                self.set_state(ST_CONSOLE_JOINED);
            } else {
                let c = n.json.pointer("/body/data/customData1").and_then(Value::as_str).unwrap_or("");
                match (c.len() == 32).then(|| msg::decode_customdata1(c)).flatten() {
                    Some(cd) => self.custom_data1 = cd,
                    None => {
                        self.queue.clear(n.id);
                        return Err(HpError::Unknown("start: bad customData1".into()));
                    }
                }
                self.set_state(ST_CUSTOMDATA1);
            }
            self.queue.clear(n.id);
            self.check_cancel()?;
            let _ = self.psn("check", None).await;
            let st = self.state();
            finished = st & ST_CONSOLE_JOINED != 0 && st & ST_CUSTOMDATA1 != 0;
        }
        Ok(())
    }

    // ---- session messages

    async fn send_message(&self, m: &SessionMessage, short: bool) -> Result<(), HpError> {
        let payload = if short { msg::serialize_short(m) } else { msg::serialize(m, self.account_id()) };
        let body = msg::session_message_envelope(&payload, self.account_id(), &self.console_uid(), true);
        self.psn("message", Some(&body)).await.map(|_| ())
    }

    /// `wait_for_session_message`: the next session message whose action is in `actions` (others
    /// are dropped; a TERMINATE cancels).
    async fn wait_message(&self, actions: u32, timeout: Duration) -> Result<SessionMessage, HpError> {
        loop {
            let n = self.queue.wait(notify::SESSION_MESSAGE_CREATED, timeout).await?;
            self.check_cancel()?;
            let Some(m) = msg::parse_session_message(&n.json) else {
                self.queue.clear(n.id);
                return Err(HpError::Unknown("bad session message".into()));
            };
            if m.action == Action::Terminate {
                self.log("Holepunch session received Terminate message");
                return Err(HpError::Canceled);
            }
            self.queue.clear(n.id);
            if (m.action as u32) & actions == 0 {
                continue;
            }
            return Ok(m);
        }
    }

    async fn wait_ack(&self, req_id: u16) -> Result<(), HpError> {
        loop {
            let m = self.wait_message(Action::Result as u32, SESSION_START_TIMEOUT).await?;
            if m.req_id == req_id {
                return Ok(());
            }
            self.log(&format!("wait_for_session_message_ack: ACK for unexpected request {}", m.req_id));
        }
    }

    async fn ack(&self, req_id: u16) -> Result<(), HpError> {
        self.send_message(&SessionMessage { action: Action::Result, req_id, error: 0, conn_request: None }, true).await
    }

    // ---- punch_hole (chiaki_holepunch_session_punch_hole)

    pub async fn punch_hole(&mut self, port_type: PortType) -> Result<(), HpError> {
        let r = self.punch_hole_inner(port_type).await;
        self.our_offer = None;
        self.local_candidates.clear();
        if r.is_err() {
            self.ipv4_sock = None;
        }
        r
    }

    async fn punch_hole_inner(&mut self, port_type: PortType) -> Result<(), HpError> {
        let st = self.state();
        if port_type == PortType::Ctrl && st & ST_CUSTOMDATA1 == 0 {
            return Err(HpError::Unknown("punch: customData1 not received".into()));
        }
        if port_type == PortType::Data && st & ST_CTRL_ESTABLISHED == 0 {
            return Err(HpError::Unknown("punch: control port not open".into()));
        }
        let rounds = if port_type == PortType::Data { DATA_OFFER_WAIT_ROUNDS } else { 1 };
        let mut round = 1;
        let console_offer = loop {
            match self.wait_message(Action::Offer as u32, SESSION_START_TIMEOUT).await {
                Err(HpError::Timeout) if round < rounds => {
                    if !self.shared.lock().unwrap().ws_open {
                        self.log("punch: the PSN push channel is closed, the console's OFFER can't reach us anymore");
                        return Err(HpError::Timeout);
                    }
                    self.log(&format!("punch: no OFFER for the data connection after {} s, waiting longer ({}/{rounds})", round * 30, round + 1));
                    let _ = self.psn("view", None).await;
                    if let Some(mut o) = self.our_offer.clone() {
                        o.req_id = self.local_req_id;
                        self.local_req_id = self.local_req_id.wrapping_add(1);
                        if self.send_message(&o, false).await.is_ok() {
                            self.our_offer = Some(o);
                        }
                    }
                    round += 1;
                }
                Err(e) => return Err(e),
                Ok(m) => break m,
            }
        };
        let Some(console_req) = console_offer.conn_request.clone() else {
            return Err(HpError::Unknown("OFFER without connRequest".into()));
        };
        self.hashed_id_console = console_req.local_hashed_id;
        self.sid_console = console_req.sid as u16;
        self.set_state(if port_type == PortType::Ctrl { ST_CTRL_OFFER_RECEIVED } else { ST_DATA_OFFER_RECEIVED });
        self.ack(console_offer.req_id).await?;
        self.check_cancel()?;
        // Our OFFER
        let our_req = self.local_req_id;
        self.local_req_id = self.local_req_id.wrapping_add(1);
        let mut offer = self.our_offer.clone().ok_or_else(|| HpError::Unknown("no offer".into()))?;
        offer.req_id = our_req;
        if let Some(cr) = offer.conn_request.as_mut() {
            cr.peer_sid = self.sid_console as u32;
        }
        let _ = self.send_message(&offer, false).await;
        self.wait_ack(our_req).await?;
        let _ = self.psn("view", None).await;
        let (sock, selected) = self.check_candidates(&console_req.candidates).await?;
        self.check_cancel()?;
        // ACCEPT
        let accept = SessionMessage {
            action: Action::Accept,
            req_id: self.local_req_id,
            error: 0,
            conn_request: Some(ConnRequest {
                sid: self.sid_local as u32,
                peer_sid: self.sid_console as u32,
                skey: [0; 16],
                nat_type: 0,
                candidates: vec![selected.0.clone()],
                default_route_mac: [0; 6],
                local_hashed_id: [0; 20],
            }),
        };
        self.send_message(&accept, false).await?;
        self.check_cancel()?;
        self.local_req_id = self.local_req_id.wrapping_add(1);
        let their_accept = self.wait_message(Action::Accept as u32, SESSION_START_TIMEOUT).await?;
        self.ack(their_accept.req_id).await?;
        self.check_cancel()?;
        self.ps_ip = selected.0.addr.clone();
        match port_type {
            PortType::Ctrl => {
                self.set_state(ST_CTRL_ESTABLISHED);
                self.ctrl_sock = Some(sock.clone());
                self.ctrl_port = selected.0.port;
            }
            PortType::Data => {
                self.set_state(ST_DATA_ESTABLISHED);
                self.data_sock = Some(sock.clone());
            }
        }
        self.check_cancel()?;
        match self.answer_requests(&sock, &selected.1, WAIT_RESPONSE_TIMEOUT).await {
            Ok(()) | Err(HpError::Timeout) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `receive_request_send_response_ps`: answers the console's follow-up requests until it is
    /// quiet for `timeout` (Timeout when none came at all).
    async fn answer_requests(&self, sock: &UdpSocket, console: &SocketAddr, timeout: Duration) -> Result<(), HpError> {
        let mut received = false;
        let mut buf = [0u8; 128];
        loop {
            let n = match tokio::time::timeout(timeout, sock.recv(&mut buf)).await {
                Err(_) => return if received { Ok(()) } else { Err(HpError::Timeout) },
                Ok(Err(_)) => continue,
                Ok(Ok(n)) => n,
            };
            if n != 88 {
                return Err(HpError::Network(format!("request of size {n}")));
            }
            let t = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
            if t == MSG_TYPE_RESP {
                continue;
            }
            if t != MSG_TYPE_REQ {
                return Err(HpError::Unknown(format!("unexpected message type {t:#x}")));
            }
            received = true;
            let req: [u8; 88] = buf[..88].try_into().unwrap();
            let resp = msg::punch_response(&req, &self.hashed_id_local, &self.hashed_id_console, self.sid_local, self.sid_console, console);
            sock.send(&resp).await.map_err(|e| HpError::Network(e.to_string()))?;
        }
    }

    /// `check_candidates`: sends the request to every console candidate (from our socket, and with
    /// random allocation also from many low-TTL probing sockets), answers the console's requests,
    /// and takes the first candidate that answers ours. Returns the socket connected to it.
    async fn check_candidates(&mut self, received: &[Candidate]) -> Result<(Arc<UdpSocket>, (Candidate, SocketAddr)), HpError> {
        if received.is_empty() {
            return Err(HpError::Unknown("no console candidates".into()));
        }
        let rid: [u8; 5] = random();
        let request = msg::punch_request(&self.hashed_id_local, &self.hashed_id_console, self.sid_local, self.sid_console, &rid);
        let main = self.ipv4_sock.clone().ok_or_else(|| HpError::Network("no socket".into()))?;
        let mut socks: Vec<Arc<UdpSocket>> = vec![main.clone()];
        if self.stun_random_allocation {
            for _ in 0..self.port_guessing_socks {
                match net::udp_socket("0.0.0.0:0".parse().unwrap(), Some(2)) {
                    Ok(s) => socks.push(Arc::new(s)),
                    Err(_) => break,
                }
            }
            self.log(&format!("check_candidates: opened {} NAT probing sockets", socks.len() - 1));
        }
        let mut cands: Vec<Candidate> = received.to_vec();
        let mut addrs: Vec<Option<SocketAddr>> = Vec::new();
        let mut responses: Vec<u32> = Vec::new();
        let mut any_sent = false;
        for c in &cands {
            let a = format!("{}:{}", bracket(&c.addr), c.port).parse::<SocketAddr>().ok();
            responses.push(0);
            addrs.push(a);
            let Some(a) = a else { continue };
            if a.is_ipv4() {
                let _ = main.send_to(&request, a).await;
                if self.stun_random_allocation && matches!(c.kind, CandidateType::Static | CandidateType::Stun) {
                    for s in &socks[1..] {
                        let _ = s.send_to(&request, a).await;
                    }
                }
            }
            any_sent = true;
        }
        if !any_sent {
            return Err(HpError::Network("no candidate reachable".into()));
        }
        let original = cands.len();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(usize, Vec<u8>, SocketAddr)>();
        let mut readers = Vec::new();
        for (i, s) in socks.iter().enumerate() {
            let s = s.clone();
            let tx = tx.clone();
            readers.push(tokio::spawn(async move {
                let mut buf = [0u8; 128];
                loop {
                    match s.recv_from(&mut buf).await {
                        Ok((n, from)) => {
                            if tx.send((i, buf[..n].to_vec(), from)).is_err() {
                                return;
                            }
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
                    }
                }
            }));
        }
        drop(tx);
        let result = async {
            let mut retry = 0;
            let got_response = false;
            let mut connecting = false;
            let mut responded = false;
            loop {
                let wait = if connecting { SELECT_CANDIDATE_CONNECTION } else { SELECT_CANDIDATE_TIMEOUT };
                let ev = tokio::time::timeout(wait, rx.recv()).await;
                let Ok(Some((si, data, from))) = ev else {
                    if retry < SELECT_CANDIDATE_TRIES && !got_response {
                        retry += 1;
                        self.log(&format!("check_candidates: resending requests to all candidates TRY {retry}"));
                        for a in addrs.iter().flatten() {
                            if a.is_ipv4() {
                                let _ = main.send_to(&request, *a).await;
                            }
                        }
                        continue;
                    } else if got_response && !connecting {
                        connecting = true;
                        continue;
                    }
                    self.log("check_candidates: waiting for candidate responses timed out");
                    return Err(HpError::HostUnreach);
                };
                let sock = socks[si].clone();
                if si > 0 {
                    let _ = sock2_ttl(&sock, 64);
                }
                // Which candidate (new addresses become DERIVED ones, at most 3)
                let from_s = from.ip().to_string();
                let idx = match cands.iter().position(|c| c.addr == from_s && c.port == from.port()) {
                    Some(i) => i,
                    None => {
                        if cands.len() - original >= EXTRA_CANDIDATE_ADDRESSES {
                            continue;
                        }
                        let mut c = Candidate::new(CandidateType::Derived);
                        c.addr = from_s.clone();
                        c.port = from.port();
                        c.addr_mapped = if from.is_ipv4() { "0.0.0.0".into() } else { "0:0:0:0:0:0:0:0".into() };
                        cands.push(c);
                        addrs.push(Some(from));
                        responses.push(0);
                        self.log(&format!("check_candidates: received new candidate at {from}"));
                        cands.len() - 1
                    }
                };
                let derived = cands[idx].kind == CandidateType::Derived;
                if data.len() != 88 {
                    if derived {
                        continue;
                    }
                    return Err(HpError::Network(format!("response of size {}", data.len())));
                }
                let t = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                let addr = addrs[idx].unwrap_or(from);
                if t == MSG_TYPE_REQ {
                    responded = true;
                    let req: [u8; 88] = data[..88].try_into().unwrap();
                    let resp = msg::punch_response(&req, &self.hashed_id_local, &self.hashed_id_console, self.sid_local, self.sid_console, &addr);
                    if sock.send_to(&resp, addr).await.is_err() && !derived {
                        return Err(HpError::Network("send response".into()));
                    }
                    if (self.stun_random_allocation || derived) && responses[idx] == 0 {
                        let _ = sock.send_to(&request, addr).await;
                    }
                    continue;
                }
                if t != MSG_TYPE_RESP {
                    if derived {
                        continue;
                    }
                    return Err(HpError::Unknown(format!("response of type {t:#x}")));
                }
                if data[0x4b..0x50] != rid {
                    self.log("check_candidates: response with unexpected request id");
                    continue;
                }
                responses[idx] += 1;
                // CHECK_CANDIDATES_REQUEST_NUMBER is 1: the first matching response selects
                let _ = responded;
                return Ok((sock, idx, addr));
            }
        }
        .await;
        for r in readers {
            r.abort();
        }
        let (sock, idx, addr) = result?;
        sock.connect(addr).await.map_err(|e| HpError::Network(e.to_string()))?;
        // The other sockets close when dropped
        self.ipv4_sock = None;
        let _ = self.answer_requests(&sock, &addr, WAIT_RESPONSE_TIMEOUT).await;
        let mut selected = cands[idx].clone();
        let local = selected.kind == CandidateType::Local || (selected.kind == CandidateType::Derived && is_private(&selected.addr));
        let src = if local { &self.local_candidates[0] } else { &self.local_candidates[1] };
        selected.addr_mapped = src.addr.clone();
        selected.port_mapped = src.port;
        Ok((sock, (selected, addr)))
    }

    // ---- fini (chiaki_holepunch_session_fini)

    pub async fn fini(&mut self) {
        let _ = self.queue.take_cancel();
        let (ws_open, created, deleted) = {
            let s = self.shared.lock().unwrap();
            (s.ws_open, s.state & ST_CREATED != 0, s.state & ST_DELETED != 0)
        };
        if created && !deleted {
            if self.psn("leave", None).await.is_err() {
                self.log("Couldn't remove our holepunch session gracefully from PlayStation servers.");
            } else if ws_open {
                if let Ok(n) = self.queue.wait(notify::MEMBER_DELETED | notify::SESSION_DELETED, SESSION_DELETION_TIMEOUT).await {
                    self.set_state(ST_DELETED);
                    self.queue.clear(n.id);
                }
            }
        }
        self.stop_relay_task().await;
    }

    async fn stop_relay_task(&mut self) {
        self.relay_stop.notify_waiters();
        if let Some(t) = self.relay_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(6), t).await;
        }
    }

    fn start_relay_task(&mut self) {
        let psn = self.psn.clone();
        let queue = self.queue.clone();
        let shared = self.shared.clone();
        let changed = self.state_changed.clone();
        let stop = self.relay_stop.clone();
        let log = self.log.clone();
        let pushctx = self.pushctx_id.clone();
        self.relay_task = Some(tokio::spawn(async move {
            let set_open = || {
                let mut s = shared.lock().unwrap();
                s.ws_open = true;
                s.state |= ST_WS_OPEN;
                drop(s);
                changed.notify_waiters();
            };
            match &*psn {
                Transport::Relay(relay) => {
                    let deadline = tokio::time::Instant::now() + SESSION_CREATION_TIMEOUT;
                    let mut opened = false;
                    let mut last: i64 = 0;
                    if !relay.open(&pushctx).await {
                        log("relay: the Oviora server did not start the PSN relay");
                    } else {
                        log("relay: PSN traffic goes through the Oviora server");
                        'poll: loop {
                            let (state, events, new_last) = tokio::select! {
                                r = relay.poll(last) => r,
                                () = stop.notified() => break 'poll,
                            };
                            last = new_last;
                            for e in events {
                                if !handle_push(&psn, &queue, &shared, &log, &e).await {
                                    break 'poll;
                                }
                            }
                            if state < 0 {
                                log("relay: the Oviora server's PSN connection failed or was closed");
                                break;
                            }
                            if state > 0 && !opened {
                                opened = true;
                                set_open();
                            }
                            if !opened && tokio::time::Instant::now() > deadline {
                                log("relay: the Oviora server's PSN connection did not open in time");
                                break;
                            }
                            let pause = Duration::from_millis(if opened { 200 } else { 300 });
                            tokio::select! {
                                () = tokio::time::sleep(pause) => {}
                                () = stop.notified() => break 'poll,
                            }
                        }
                    }
                    relay.close().await;
                }
                Transport::Direct(d) => {
                    use futures_util::{SinkExt, StreamExt};
                    use tokio_tungstenite::tungstenite::Message;
                    let ws = match d.ws_fqdn().await {
                        Some(f) => d.connect_ws(&f).await,
                        None => {
                            log("websocket: could not get the push server address");
                            None
                        }
                    };
                    if let Some(mut ws) = ws {
                        log("websocket: PSN push channel open");
                        set_open();
                        let mut ping = tokio::time::interval(Duration::from_secs(5));
                        'ws: loop {
                            tokio::select! {
                                _ = ping.tick() => {
                                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                                        break 'ws;
                                    }
                                }
                                m = ws.next() => match m {
                                    Some(Ok(Message::Text(t))) => {
                                        if !handle_push(&psn, &queue, &shared, &log, t.as_str()).await {
                                            break 'ws;
                                        }
                                    }
                                    Some(Ok(Message::Binary(b))) => {
                                        let t = String::from_utf8_lossy(&b).into_owned();
                                        if !handle_push(&psn, &queue, &shared, &log, &t).await {
                                            break 'ws;
                                        }
                                    }
                                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break 'ws,
                                    _ => {}
                                },
                                () = stop.notified() => break 'ws,
                            }
                        }
                        let _ = ws.close(None).await;
                    } else {
                        log("websocket: push notification websocket failed to open");
                    }
                }
            }
            let mut s = shared.lock().unwrap();
            s.ws_open = false;
            if s.state & ST_WS_OPEN == 0 {
                s.state |= ST_WS_FAILED;
            }
            drop(s);
            changed.notify_waiters();
        }));
    }
}

async fn psn_perform(relay: &Transport, session_id: &str, op: &str, body: Option<&str>, log: &LogFn) -> Result<String, HpError> {
    let sid = (!session_id.is_empty()).then_some(session_id);
    match relay.http(op, sid, body).await {
        Err(RelayHttpError::Unreached(why)) => {
            log(&format!("request {op}: server not reached ({why})"));
            Err(HpError::Network(format!("request {op}")))
        }
        Err(RelayHttpError::Refused(why)) => {
            log(&format!("request {op}: refused by the Oviora server: {why}"));
            Err(HpError::Refused(why))
        }
        Ok((status, _)) if status <= 0 => Err(HpError::Network(format!("request {op}"))),
        Ok((status, answer)) if status >= 400 => {
            // Sony's error number and sentence; nothing of the request
            let why: String = serde_json::from_str::<Value>(&answer)
                .ok()
                .and_then(|j| j.get("error").map(|e| format!("{} {}", e["code"], e["message"].as_str().unwrap_or(""))))
                .unwrap_or_default();
            log(&format!("relay: request {op} answered with HTTP {status} {}", why.chars().take(160).collect::<String>()));
            Err(HpError::HttpNonOk(status))
        }
        Ok((_, b)) => Ok(b),
    }
}

/// `handle_push_payload`: queues the notification; ACKs OFFERs nobody waits for; false when our
/// session was deleted on PSN.
async fn handle_push(relay: &Transport, queue: &NotificationQueue, shared: &Mutex<Shared>, log: &LogFn, payload: &str) -> bool {
    let Ok(json) = serde_json::from_str::<Value>(payload) else {
        log("push notification: parsing JSON failed");
        return true;
    };
    let kind = msg::notification_type(&json);
    let (should_ack, session_id, account_id, console_uid) = {
        let s = shared.lock().unwrap();
        let ack = (s.state & ST_CTRL_OFFER_RECEIVED != 0 && s.state & ST_CTRL_ESTABLISHED == 0) || s.state & ST_DATA_OFFER_RECEIVED != 0;
        (ack, s.session_id.clone(), s.account_id, s.console_uid)
    };
    if should_ack && kind == notify::SESSION_MESSAGE_CREATED {
        if let Some(m) = msg::parse_session_message(&json) {
            if m.action == Action::Offer {
                let ack = SessionMessage { action: Action::Result, req_id: m.req_id, error: 0, conn_request: None };
                let body = msg::session_message_envelope(&msg::serialize_short(&ack), account_id, &console_uid, true);
                let _ = psn_perform(relay, &session_id, "message", Some(&body), log).await;
            }
        }
    }
    let mut deleted = false;
    if kind == notify::SESSION_DELETED {
        let id = json.pointer("/body/data/sessionId").and_then(Value::as_str);
        match id {
            Some(d) if !session_id.is_empty() && d != session_id => {
                log("push notification: ignoring deletion of an unrelated session");
            }
            _ => deleted = true,
        }
    }
    queue.push(kind, json);
    if deleted {
        log("push notification: holepunch session was deleted on PSN");
        return false;
    }
    true
}

fn guesses(stun_c: &Candidate, count: usize) -> Vec<Candidate> {
    let base = stun_c.port as i32;
    (0..count)
        .map(|i| {
            let i = i as i32;
            let delta = if i == 0 { 0 } else if i % 2 == 1 { (i + 1) / 2 } else { -(i / 2) };
            let mut port = base + delta;
            if port > 65535 {
                port = 49152 + (port - 65535 - 1);
            } else if port < 1024 {
                port = 65535 - (1024 - port);
            }
            let mut c = Candidate::new(CandidateType::Stun);
            c.addr_mapped = "0.0.0.0".into();
            c.addr = stun_c.addr.clone();
            c.port = port as u16;
            c
        })
        .collect()
}

fn bracket(a: &str) -> String {
    if a.contains(':') { format!("[{a}]") } else { a.to_owned() }
}

/// The Oviora-fixed private address check of check_candidates.
fn is_private(a: &str) -> bool {
    if a.contains('.') {
        a.starts_with("10.") || a.starts_with("192.168.") || (16..32).any(|j| a.starts_with(&format!("172.{j}.")))
    } else {
        ["FC", "fc", "FD", "fd"].iter().any(|p| a.starts_with(p))
    }
}

fn sock2_ttl(s: &UdpSocket, ttl: u32) -> std::io::Result<()> {
    s.set_ttl(ttl)
}

#[allow(dead_code)]
fn unused(_: IpAddr, _: Ipv4Addr) {}
