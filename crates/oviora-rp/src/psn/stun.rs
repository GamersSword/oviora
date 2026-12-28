//! STUN as holepunch.c uses it (stun.h): our external address and how the NAT hands out ports, asked
//! from the built-in servers one after the other on the socket the console will be reached through.

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use tokio::net::UdpSocket;

use super::session::LogFn;

const BUILTIN: [(&str, u16); 9] = [
    ("stun.l.google.com", 19302),
    ("stun.cloudflare.com", 3478),
    ("stun.nextcloud.com", 3478),
    ("stun.moonlight-stream.org", 3478),
    ("stun1.l.google.com", 19302),
    ("stun2.l.google.com", 19302),
    ("stun3.l.google.com", 19302),
    ("stun4.l.google.com", 19302),
    ("stun.nextcloud.com", 443),
];
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const RESOLVE_BUDGET: Duration = Duration::from_millis(2500);

/// The server that answered last time is asked first (process-wide, like stun.h's cache).
static LAST_GOOD: Mutex<Option<(String, u16)>> = Mutex::new(None);

struct Target {
    host: String,
    port: u16,
    addr: SocketAddr,
}

async fn targets(log: &LogFn) -> Vec<Target> {
    let mut names: Vec<(String, u16)> = Vec::new();
    if let Some(g) = LAST_GOOD.lock().unwrap().clone() {
        names.push(g);
    }
    for (h, p) in BUILTIN {
        if !names.iter().any(|(nh, np)| nh.eq_ignore_ascii_case(h) && *np == p) {
            names.push((h.to_owned(), p));
        }
    }
    let lookups = names.iter().map(|(h, p)| {
        let q = format!("{h}:{p}");
        async move { tokio::net::lookup_host(q).await.ok().and_then(|mut a| a.find(|x| x.is_ipv4())) }
    });
    let resolved = futures_join(lookups.collect(), RESOLVE_BUDGET).await;
    let mut out: Vec<Target> = Vec::new();
    for ((host, port), addr) in names.into_iter().zip(resolved.into_iter().chain(std::iter::repeat(None))) {
        match addr {
            Some(a) if !out.iter().any(|t| t.addr == a) => out.push(Target { host, port, addr: a }),
            Some(_) => {}
            None => log(&format!("STUN: could not resolve {host}")),
        }
    }
    out
}

/// All at once; what is there when the budget ends counts. One slow name must not take the others with it: that
/// left no server at all and the connection failed before it began.
async fn futures_join<F: std::future::Future<Output = Option<SocketAddr>>>(fs: Vec<F>, budget: Duration) -> Vec<Option<SocketAddr>> {
    let mut pending: Vec<_> = fs.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut results: Vec<Option<SocketAddr>> = vec![None; pending.len()];
    let all = std::future::poll_fn(|cx| {
        let mut all = true;
        for (i, slot) in pending.iter_mut().enumerate() {
            if let Some(f) = slot {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => {
                        results[i] = v;
                        *slot = None;
                    }
                    std::task::Poll::Pending => all = false,
                }
            }
        }
        if all { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
    });
    let _ = tokio::time::timeout(budget, all).await;
    results
}

/// One binding request; late answers of earlier servers are skipped (`stun_query_target`).
async fn query(sock: &UdpSocket, t: &Target) -> Option<(String, u16)> {
    use oviora_proto::holepunch::stun::{StunResponse, build_binding_request, parse_binding_response};
    let mut tid = [0u8; 12];
    let _ = getrandom::fill(&mut tid);
    let req = build_binding_request(&tid);
    sock.send_to(&req, t.addr).await.ok()?;
    let deadline = tokio::time::Instant::now() + REPLY_TIMEOUT;
    let mut buf = [0u8; 256];
    loop {
        let (n, _) = match tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
            Err(_) => return None,
            Ok(Err(_)) => continue,
            Ok(Ok(v)) => v,
        };
        match parse_binding_response(&buf[..n], &req) {
            StunResponse::Mapped { addr, port } => return Some((addr, port)),
            StunResponse::OtherTransaction => continue,
            _ => return None,
        }
    }
}

/// `get_client_addr_remote_stun` for IPv4: the allocation test the first time (increment -1),
/// a plain external-address query afterwards.
pub async fn external_address(sock: &UdpSocket, increment: &mut i32, random: &mut bool, log: &LogFn) -> Option<(String, u16)> {
    let ts = targets(log).await;
    if *increment == -1 {
        let mut results: Vec<(String, u16)> = Vec::new();
        let mut first: Option<(String, u16)> = None;
        for t in &ts {
            if results.len() == 4 {
                break;
            }
            match query(sock, t).await {
                Some(r) => {
                    if first.is_none() {
                        first = Some((t.host.clone(), t.port));
                    }
                    results.push(r);
                }
                None => log(&format!("Failed to get external address from {}:{}, retrying with another STUN server...", t.host, t.port)),
            }
        }
        if let Some(f) = first {
            *LAST_GOOD.lock().unwrap() = Some(f);
        }
        let (addr, port, inc, rnd) = allocation(&results)?;
        *increment = inc;
        *random |= rnd;
        log(&format!("STUN: {} answers, external {addr}:{port}, allocation increment {inc}, random {rnd}", results.len()));
        return Some((addr, port));
    }
    for t in &ts {
        if let Some(r) = query(sock, t).await {
            *LAST_GOOD.lock().unwrap() = Some((t.host.clone(), t.port));
            return Some(r);
        }
    }
    log("Failed to get external address from any STUN server.");
    None
}

/// The decision of `stun_port_allocation_test` from up to 4 answers in order:
/// (address, port, allocation increment, random allocation).
pub fn allocation(r: &[(String, u16)]) -> Option<(String, u16, i32, bool)> {
    oviora_proto::holepunch::stun::stun_allocation_from_results(r).map(|a| (a.addr, a.port, a.increment, a.random))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_cases() {
        let r = |v: &[(&str, u16)]| v.iter().map(|(a, p)| (a.to_string(), *p)).collect::<Vec<_>>();
        assert_eq!(allocation(&r(&[("1.2.3.4", 5000)])), Some(("1.2.3.4".into(), 5000, 0, false)));
        assert_eq!(allocation(&r(&[("1.2.3.4", 5000), ("1.2.3.4", 5002)])), Some(("1.2.3.4".into(), 5006, 2, false)));
        let same = r(&[("1.2.3.4", 5000), ("1.2.3.4", 5000), ("1.2.3.4", 5000), ("1.2.3.4", 5000)]);
        assert_eq!(allocation(&same), Some(("1.2.3.4".into(), 5000, 0, false)));
        let rnd = r(&[("1.2.3.4", 5000), ("1.2.3.4", 6100), ("1.2.3.4", 5400), ("1.2.3.4", 9000)]);
        assert!(allocation(&rnd).unwrap().3);
    }

    #[tokio::test]
    async fn a_slow_name_does_not_take_the_others() {
        let a: SocketAddr = "192.0.2.1:3478".parse().unwrap();
        let names: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = Option<SocketAddr>>>>> =
            vec![Box::pin(async move { Some(a) }), Box::pin(std::future::pending()), Box::pin(async { None })];
        assert_eq!(futures_join(names, Duration::from_millis(30)).await, vec![Some(a), None, None]);
    }
}
