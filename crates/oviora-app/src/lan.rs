// "Bu ağda": PS5s on this PC's network, found with discovery search packets (read-only: SRCH only, never a
// wake-up). The same targets as src/remoteplay/Discovery.cpp: the limited broadcast plus the directed broadcast of
// every IPv4 interface that is up (Windows sends 255.255.255.255 out of one interface only).
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oviora_proto::discovery::client::DiscoveryClient;
use oviora_proto::discovery::{DiscoveryHost, DiscoveryTracker};
use tokio::sync::Notify;

/// Search every second; a PS5 that stops answering is dropped after 10 searches
const PING: Duration = Duration::from_millis(1000);
const DROP_PINGS: u64 = 10;

#[derive(Default)]
pub struct LanState {
    pub hosts: Mutex<Vec<DiscoveryHost>>,
    pub enabled: AtomicBool,
    pub wake: Notify,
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
        let mut dirty = tracker.advance_ping();
        for target in broadcast_targets() {
            let _ = client.send_search(IpAddr::V4(target), true).await;
        }
        let until = Instant::now() + PING;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match client.recv_host_timeout(left).await {
                Ok(Some(Ok(host))) if host.is_ps5() => dirty |= tracker.on_host_received(host),
                Ok(Some(_)) => {}
                Ok(None) => break,
                // Windows reports an ICMP "port unreachable" from an earlier send as a receive error
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        if dirty {
            *state.hosts.lock().unwrap() = tracker.hosts().to_vec();
            changed();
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
