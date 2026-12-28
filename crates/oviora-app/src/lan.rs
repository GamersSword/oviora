// "Bu ağda": PS5s on this PC's network, found with discovery search packets (read-only: SRCH only, never a
// wake-up). The same targets as src/remoteplay/Discovery.cpp: the limited broadcast plus the directed broadcast of
// every IPv4 interface that is up (Windows sends 255.255.255.255 out of one interface only).
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oviora_proto::discovery::client::DiscoveryClient;
use oviora_proto::discovery::{DiscoveryHost, DiscoveryTracker, HostState};
use tokio::sync::Notify;

/// Search every second; a PS5 that stops answering is dropped after 10 searches
const PING: Duration = Duration::from_millis(1000);
const DROP_PINGS: u64 = 10;
/// While a PS5 streams: one small question, so its game stays known and its end is seen; more would only cost the stream
const PING_STREAMING: Duration = Duration::from_secs(5);

fn streaming() -> bool {
    #[cfg(feature = "engine")]
    return crate::stream::active();
    #[cfg(not(feature = "engine"))]
    false
}

#[derive(Default)]
pub struct LanState {
    pub hosts: Mutex<Vec<DiscoveryHost>>,
    pub enabled: AtomicBool,
    pub wake: Notify,
    pub apps: Mutex<HashMap<String, AppSeen>>,
}

/// What a PS5 that is on said about its running game, by address
#[derive(Default, Clone, Copy, Debug)]
pub struct AppSeen {
    /// Answers that named one, ever
    pub named: u32,
    /// Answers without one since the last that did
    pub none: u32,
}

impl LanState {
    /// One round's answers: (address, a game was named)
    fn heard(&self, round: &HashMap<String, bool>) {
        let mut apps = self.apps.lock().unwrap();
        for (address, named) in round {
            let a = apps.entry(address.clone()).or_default();
            if *named {
                *a = AppSeen { named: a.named + 1, none: 0 };
            } else {
                a.none += 1;
            }
        }
    }
}

/// Runs for the life of the runtime; `changed` is called (on a tokio thread) whenever the list changes
pub async fn run(state: Arc<LanState>, changed: impl Fn() + Send + Sync + 'static) {
    let client = match DiscoveryClient::bind_v4().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lan discovery: bind failed: {e}");
            return;
        }
    };
    let mut tracker = DiscoveryTracker::new(16, DROP_PINGS);
    let mut rounds = 0u32;
    loop {
        if !state.enabled.load(Ordering::Relaxed) {
            let had = !std::mem::take(&mut *state.hosts.lock().unwrap()).is_empty();
            tracker = DiscoveryTracker::new(16, DROP_PINGS);
            if had {
                changed();
            }
            state.wake.notified().await;
            continue;
        }
        rounds += 1;
        // A streaming PS5 may answer rarely: it is not dropped sooner than before
        let mut dirty = (!streaming() || rounds.is_multiple_of(6)) && tracker.advance_ping();
        for target in broadcast_targets() {
            let _ = client.send_search(IpAddr::V4(target), true).await;
        }
        let until = Instant::now() + PING;
        let mut round = HashMap::new();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match client.recv_host_timeout(left).await {
                Ok(Some(Ok(host))) if host.is_ps5() => {
                    if let Some(a) = host.host_addr.clone().filter(|_| host.state == HostState::Ready) {
                        let named = host.running_app_titleid.as_ref().is_some_and(|t| !t.is_empty());
                        *round.entry(a).or_insert(false) |= named;
                    }
                    dirty |= tracker.on_host_received(host)
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                // Windows reports an ICMP "port unreachable" from an earlier send as a receive error
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        state.heard(&round);
        if dirty {
            *state.hosts.lock().unwrap() = tracker.hosts().to_vec();
            changed();
        }
        let asked = Instant::now();
        while streaming() && asked.elapsed() < PING_STREAMING {
            tokio::time::sleep(PING).await;
        }
    }
}

fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    for b in directed_broadcasts() {
        if !out.contains(&b) {
            out.push(b);
        }
    }
    out
}

#[cfg(windows)]
fn directed_broadcasts() -> Vec<Ipv4Addr> {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;
    let mut out = Vec::new();
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    let mut code = ERROR_BUFFER_OVERFLOW;
    for _ in 0..3 {
        if code != ERROR_BUFFER_OVERFLOW {
            break;
        }
        buf = vec![0u64; (size as usize).div_ceil(8)];
        code = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
    }
    if code != 0 {
        return out;
    }
    let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !adapter.is_null() {
        let a = unsafe { &*adapter };
        if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK && a.IfType != IF_TYPE_TUNNEL {
            let mut entry = a.FirstUnicastAddress;
            while !entry.is_null() {
                let e = unsafe { &*entry };
                let sa = e.Address.lpSockaddr;
                let prefix = e.OnLinkPrefixLength as u32;
                if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET && prefix > 0 && prefix <= 30 {
                    let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                    let addr = u32::from_be(unsafe { sin.sin_addr.S_un.S_addr });
                    if addr >> 24 != 127 && addr >> 16 != 0xa9fe && addr != 0 {
                        let mask = u32::MAX << (32 - prefix);
                        out.push(Ipv4Addr::from(addr | !mask));
                    }
                }
                entry = e.Next;
            }
        }
        adapter = a.Next;
    }
    out
}

#[cfg(not(windows))]
fn directed_broadcasts() -> Vec<Ipv4Addr> {
    Vec::new()
}
