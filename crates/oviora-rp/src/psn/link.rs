//! The session's side of a PSN connection: RUDP over the punched control hole (PSN registration, the
//! session request and ctrl as session.c / regist.c / ctrl.c run them over RUDP), and the data hole.
//! The session machine still sees its TCP channels; this emulates them: opening one is RUDP's
//! INIT/COOKIE, the HTTP request goes as a SESSION message and its answer comes back as data, the
//! session request ends with ACK/FINISH, ctrl continues with RUDP ctrl messages.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use oviora_proto::regist::{PsnRegistCrypto, build_regist_request, parse_response};
use oviora_proto::rudp::{Rudp, RudpError, RudpEvent, RudpFrame, RudpRequest, init_response_cookie, psn_http_response};
use oviora_proto::session_machine::RpChannel;
use oviora_proto::types::Target;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use super::session::{HolepunchSession, RegistInfo};

/// What a finished RUDP step means for the emulated channel.
#[derive(Debug)]
pub enum LinkEvent {
    Connected(RpChannel),
    ConnectFailed(RpChannel),
    Data(RpChannel, Vec<u8>),
    Closed(RpChannel),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Init,
    Cookie,
    Connected { rc: u16 },
    Http,
    Finishing,
    Ctrl,
}

pub struct PsnLink {
    pub rudp: Rudp,
    pub ctrl_sock: Arc<UdpSocket>,
    pub rx: mpsc::UnboundedReceiver<Vec<u8>>,
    reader: tokio::task::JoinHandle<()>,
    started: Instant,
    chan: Option<(RpChannel, Stage)>,
    /// A request that waits until the previous one finished (one RUDP request at a time).
    queued: VecDeque<(RpChannel, Vec<u8>)>,
    pub data_sock: Option<Arc<UdpSocket>>,
    pub hp: Option<HolepunchSession>,
}

fn rand32() -> u32 {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    u32::from_ne_bytes(b)
}

impl PsnLink {
    pub fn new(hp: HolepunchSession) -> Option<Self> {
        let ctrl_sock = hp.ctrl_sock.clone()?;
        let (tx, rx) = mpsc::unbounded_channel();
        let s = ctrl_sock.clone();
        let reader = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                match s.recv(&mut buf).await {
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
                }
            }
        });
        Some(Self {
            rudp: Rudp::new(rand32(), rand32()),
            ctrl_sock,
            rx,
            reader,
            started: Instant::now(),
            chan: None,
            queued: VecDeque::new(),
            data_sock: None,
            hp: Some(hp),
        })
    }

    fn now(&self) -> u64 {
        1_000_000 + self.started.elapsed().as_micros() as u64
    }

    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        self.rudp
            .poll_timeout()
            .map(|us| tokio::time::Instant::from_std(self.started + Duration::from_micros(us.saturating_sub(1_000_000))))
    }

    /// Sends what RUDP queued.
    pub fn flush(&mut self) {
        while let Some(d) = self.rudp.poll_transmit() {
            let _ = self.ctrl_sock.try_send(&d);
        }
    }

    pub fn on_datagram(&mut self, d: &[u8]) {
        let now = self.now();
        self.rudp.handle_datagram(d, now);
    }

    pub fn on_timeout(&mut self) {
        let now = self.now();
        self.rudp.handle_timeout(now);
    }

    /// One request run to its end before the session machine starts (PSN registration).
    async fn request(&mut self, req: RudpRequest) -> Result<RudpFrame, RudpError> {
        let now = self.now();
        self.rudp.start_request(req, now)?;
        loop {
            self.flush();
            while let Some(ev) = self.rudp.poll_event() {
                if let RudpEvent::RequestDone(r) = ev {
                    return r;
                }
            }
            let deadline = self.deadline().unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(10));
            tokio::select! {
                d = self.rx.recv() => match d {
                    Some(d) => self.on_datagram(&d),
                    None => return Err(RudpError::Network),
                },
                () = tokio::time::sleep_until(deadline) => self.on_timeout(),
            }
        }
    }

    /// `chiaki_regist` over RUDP with the holepunch info: the registration key and morning for the
    /// session (the PSN registration replaces a saved LAN pairing).
    pub async fn psn_regist(&mut self, info: &RegistInfo, account_id: &[u8; 8]) -> Result<([u8; 16], [u8; 16]), String> {
        let init = self.request(RudpRequest::init()).await.map_err(|e| format!("regist rudp init: {e:?}"))?;
        let cookie = init_response_cookie(&init).map_err(|e| format!("regist cookie: {e:?}"))?;
        let cr = self.request(RudpRequest::cookie(cookie)).await.map_err(|e| format!("regist rudp cookie: {e:?}"))?;
        let mut ambassador = [0u8; 16];
        let _ = getrandom::fill(&mut ambassador);
        let crypto = PsnRegistCrypto {
            data1: info.data1,
            data2: info.data2,
            custom_data1: info.custom_data1,
            regist_local_ip: info.regist_local_ip.clone(),
        };
        let req = build_regist_request(Target::Ps5_1, &ambassador, None, Some(account_id), 0, Some(&crypto))
            .map_err(|e| format!("regist request: {e:?}"))?;
        let resp = self
            .request(RudpRequest::session(cr.remote_counter, req.to_wire_bytes()))
            .await
            .map_err(|e| format!("regist http: {e:?}"))?;
        let http = psn_http_response(&resp, 1500).map_err(|e| format!("regist response: {e:?}"))?;
        if let Err(e) = self.request(RudpRequest::finish(http.remote_counter)).await {
            // "REGIST - Failed to finish rudp, continuing..."
            let _ = e;
        }
        let host = parse_response(Target::Ps5_1, &req.rpcrypt, &http.received).map_err(|e| format!("regist parse: {e:?}"))?;
        let mut regist_key = [0u8; 16];
        let n = host.rp_regist_key.len().min(16);
        regist_key[..n].copy_from_slice(&host.rp_regist_key[..n]);
        Ok((regist_key, host.rp_key))
    }

    // ---- the emulated channels (event driven, while the machine runs)

    pub fn open(&mut self, channel: RpChannel) {
        if self.chan.is_some_and(|(_, st)| st == Stage::Ctrl) && matches!(channel, RpChannel::SessionRequest(_)) {
            return;
        }
        self.chan = Some((channel, Stage::Init));
        let now = self.now();
        if self.rudp.start_request(RudpRequest::init(), now).is_err() {
            self.chan = None;
        }
    }

    pub fn send(&mut self, channel: RpChannel, data: Vec<u8>, out: &mut Vec<LinkEvent>) {
        match self.chan {
            Some((c, Stage::Connected { rc })) if c == channel => {
                let now = self.now();
                if self.rudp.start_request(RudpRequest::session(rc, data), now).is_ok() {
                    self.chan = Some((c, Stage::Http));
                } else {
                    out.push(LinkEvent::Closed(c));
                }
            }
            Some((c, Stage::Ctrl)) if c == channel => {
                let now = self.now();
                if self.rudp.send_ctrl_message(&data, now).is_err() {
                    out.push(LinkEvent::Closed(c));
                }
            }
            _ => self.queued.push_back((channel, data)),
        }
    }

    pub fn close(&mut self, channel: RpChannel) {
        if let Some((c, st)) = self.chan
            && c == channel
            && st == Stage::Ctrl
        {
            self.rudp.stop_ctrl();
            self.chan = None;
        }
    }

    pub fn switch_to_stream(&mut self) {
        let mut r = [0u8; 16];
        let _ = getrandom::fill(&mut r);
        let now = self.now();
        let _ = self.rudp.send_switch_to_stream_connection(&r, now);
    }

    /// RUDP's events → channel events for the machine.
    pub fn events(&mut self, out: &mut Vec<LinkEvent>) {
        while let Some(ev) = self.rudp.poll_event() {
            match ev {
                RudpEvent::RequestDone(r) => self.request_done(r, out),
                RudpEvent::CtrlData(d) => {
                    if let Some((c, Stage::Ctrl)) = self.chan {
                        out.push(LinkEvent::Data(c, d));
                    }
                }
                RudpEvent::Finish | RudpEvent::CtrlRecvFailed => {
                    if let Some((c, Stage::Ctrl)) = self.chan {
                        out.push(LinkEvent::Closed(c));
                    }
                }
                _ => {}
            }
        }
        // A request queued behind the previous one
        if self.chan.is_none_or(|(_, st)| matches!(st, Stage::Connected { .. } | Stage::Ctrl))
            && let Some((c, d)) = self.queued.pop_front()
        {
            self.send(c, d, out);
        }
    }

    fn request_done(&mut self, r: Result<RudpFrame, RudpError>, out: &mut Vec<LinkEvent>) {
        let Some((c, st)) = self.chan else { return };
        match (st, r) {
            (Stage::Init, Ok(f)) => match init_response_cookie(&f) {
                Ok(cookie) => {
                    let now = self.now();
                    let _ = self.rudp.start_request(RudpRequest::cookie(cookie), now);
                    self.chan = Some((c, Stage::Cookie));
                }
                Err(_) => {
                    self.chan = None;
                    out.push(LinkEvent::ConnectFailed(c));
                }
            },
            (Stage::Cookie, Ok(f)) => {
                self.chan = Some((c, Stage::Connected { rc: f.remote_counter }));
                out.push(LinkEvent::Connected(c));
            }
            (Stage::Init | Stage::Cookie, Err(_)) => {
                self.chan = None;
                out.push(LinkEvent::ConnectFailed(c));
            }
            (Stage::Http, Ok(f)) => match psn_http_response(&f, 512) {
                Ok(http) => {
                    out.push(LinkEvent::Data(c, http.received.clone()));
                    let now = self.now();
                    if matches!(c, RpChannel::Ctrl(_)) {
                        self.rudp.send_ack(http.remote_counter);
                        self.rudp.start_ctrl(now);
                        self.chan = Some((c, Stage::Ctrl));
                    } else {
                        let _ = self.rudp.start_request(RudpRequest::finish(http.remote_counter), now);
                        self.chan = Some((c, Stage::Finishing));
                    }
                }
                Err(_) => {
                    self.chan = None;
                    out.push(LinkEvent::Closed(c));
                }
            },
            (Stage::Http, Err(_)) => {
                self.chan = None;
                out.push(LinkEvent::Closed(c));
            }
            (Stage::Finishing, _) => self.chan = None,
            _ => {}
        }
    }
}

impl Drop for PsnLink {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
