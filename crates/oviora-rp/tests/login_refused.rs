//! A PS5 on its user selection screen refuses the login: the session ends soon and says so, instead of going on
//! with a made-up session id.

#[path = "../examples/fake_ps5.rs"]
mod fake_ps5;

use std::time::{Duration, Instant};

use oviora_rp::{LanTarget, QuitReason, RemotePlaySession, RpEvent, RpPorts, SessionStage, StreamProfile};

fn session(port: u16) -> RemotePlaySession {
    let ports = RpPorts { session: port, ..RpPorts::default() };
    let target = LanTarget { host: "127.0.0.1".into(), ps5: true, regist_key: [0; 16], morning: [0; 16], ports };
    RemotePlaySession::connect(target, StreamProfile::default()).unwrap()
}

#[test]
fn a_refused_login_ends_soon() {
    let ps5 = fake_ps5::start(0, Duration::from_secs(600)).unwrap();
    let (s, began) = (session(ps5.port), Instant::now());
    let mut stages = Vec::new();
    let end = loop {
        match s.events().recv_timeout(Duration::from_secs(10)).unwrap() {
            RpEvent::Stage(st) => stages.push(st),
            RpEvent::Closed { reason, reason_str } => break (reason, reason_str),
            _ => {}
        }
    };
    assert_eq!(end.0, QuitReason::PsnCtrlLoginRejected, "{:?}", end.1);
    assert_eq!(end.1.as_deref(), Some("ctrl login state 0x2"));
    assert!(began.elapsed() < Duration::from_secs(4), "{:?}", began.elapsed());
    assert!(!stages.contains(&SessionStage::Senkusha));
}

#[test]
fn an_accepted_login_goes_on() {
    let ps5 = fake_ps5::start(0, Duration::ZERO).unwrap();
    let s = session(ps5.port);
    loop {
        match s.events().recv_timeout(Duration::from_secs(10)).unwrap() {
            RpEvent::Stage(SessionStage::Senkusha) => break,
            RpEvent::Closed { reason, .. } => panic!("{reason:?}"),
            _ => {}
        }
    }
}
