//! Socket helpers of the holepunch code: this PC's LAN address (`get_client_addr_local`) and the UDP
//! sockets it punches with (reuse, TTL, non-blocking).

use std::net::{Ipv4Addr, SocketAddr, UdpSocket as StdUdp};

/// This PC's LAN IPv4 address as holepunch.c picks it on Windows: the first address of a Wi-Fi or
/// Ethernet adapter, where a Wi-Fi one ends the search and an Ethernet one is taken unless a later
/// Wi-Fi adapter has an address.
#[cfg(windows)]
pub fn local_ipv4() -> Option<Ipv4Addr> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetAdaptersInfo, IP_ADAPTER_INFO};
    const MIB_IF_TYPE_ETHERNET: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;
    let mut len: u32 = std::mem::size_of::<IP_ADAPTER_INFO>() as u32;
    let mut buf: Vec<u64> = vec![0; (len as usize).div_ceil(8)];
    // SAFETY: GetAdaptersInfo writes at most `len` bytes into `buf` (8-byte aligned) and links the
    // records inside it; the walk below stays inside that buffer.
    unsafe {
        let mut r = GetAdaptersInfo(buf.as_mut_ptr().cast(), &mut len);
        if r == ERROR_BUFFER_OVERFLOW {
            buf = vec![0; (len as usize).div_ceil(8)];
            r = GetAdaptersInfo(buf.as_mut_ptr().cast(), &mut len);
        }
        if r != NO_ERROR {
            return None;
        }
        let mut found: Option<Ipv4Addr> = None;
        let mut ethernet = false;
        let mut p = buf.as_ptr() as *const IP_ADAPTER_INFO;
        while !p.is_null() {
            let a = &*p;
            if a.Type != IF_TYPE_IEEE80211 && a.Type != MIB_IF_TYPE_ETHERNET {
                p = a.Next;
                continue;
            }
            let mut s = &a.IpAddressList as *const windows_sys::Win32::NetworkManagement::IpHelper::IP_ADDR_STRING;
            let mut status = false;
            while !s.is_null() {
                let raw = &(*s).IpAddress.String;
                let text: String = raw.iter().take_while(|&&c| c != 0).map(|&c| c as u8 as char).collect();
                if !text.is_empty() && text != "0.0.0.0" {
                    if let Ok(ip) = text.parse::<Ipv4Addr>() {
                        found = Some(ip);
                        status = true;
                        ethernet = a.Type == MIB_IF_TYPE_ETHERNET;
                    }
                    break;
                }
                s = (*s).Next;
            }
            if status && !ethernet {
                break;
            }
            p = a.Next;
        }
        found
    }
}

/// Other systems: the first up, non-loopback IPv4 interface (the desktop app is Windows-only).
#[cfg(not(windows))]
pub fn local_ipv4() -> Option<Ipv4Addr> {
    // The address a UDP socket would leave from towards the internet (nothing is sent)
    let s = StdUdp::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// A UDP socket on `bind` with SO_REUSEADDR (holepunch.c sets it before binding), optionally a low
/// TTL (the NAT probing sockets: 2, so the packets only open the NAT), non-blocking for tokio.
pub fn udp_socket(bind: SocketAddr, ttl: Option<u32>) -> std::io::Result<tokio::net::UdpSocket> {
    let s = raw_udp(bind)?;
    if let Some(t) = ttl {
        s.set_ttl(t)?;
    }
    s.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(s)
}

#[cfg(windows)]
fn raw_udp(bind: SocketAddr) -> std::io::Result<StdUdp> {
    use std::os::windows::io::FromRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, INVALID_SOCKET, IPPROTO_UDP, SO_REUSEADDR, SOCK_DGRAM, SOL_SOCKET, WSAStartup, WSADATA,
        bind as wbind, closesocket, setsockopt, socket,
    };
    // SAFETY: plain WinSock calls on a socket we own until it is handed to std (which closes it).
    unsafe {
        let mut wsa: WSADATA = std::mem::zeroed();
        WSAStartup(0x0202, &mut wsa);
        let family = if bind.is_ipv4() { AF_INET } else { AF_INET6 };
        let s = socket(family as i32, SOCK_DGRAM, IPPROTO_UDP);
        if s == INVALID_SOCKET {
            return Err(std::io::Error::last_os_error());
        }
        let one: u32 = 1;
        setsockopt(s, SOL_SOCKET, SO_REUSEADDR, (&raw const one).cast(), 4);
        let (ptr, len) = sockaddr_of(&bind);
        if wbind(s, ptr.as_ptr().cast(), len) != 0 {
            let e = std::io::Error::last_os_error();
            closesocket(s);
            return Err(e);
        }
        let std = StdUdp::from_raw_socket(s as u64);
        // No WSAECONNRESET after an ICMP port unreachable of an earlier probe
        crate::runtime::disable_udp_connreset(&std);
        Ok(std)
    }
}

#[cfg(windows)]
fn sockaddr_of(a: &SocketAddr) -> ([u8; 28], i32) {
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    let mut out = [0u8; 28];
    match a {
        SocketAddr::V4(v4) => {
            out[0..2].copy_from_slice(&(AF_INET).to_ne_bytes());
            out[2..4].copy_from_slice(&v4.port().to_be_bytes());
            out[4..8].copy_from_slice(&v4.ip().octets());
            (out, 16)
        }
        SocketAddr::V6(v6) => {
            out[0..2].copy_from_slice(&(AF_INET6).to_ne_bytes());
            out[2..4].copy_from_slice(&v6.port().to_be_bytes());
            out[4..8].copy_from_slice(&v6.flowinfo().to_be_bytes());
            out[8..24].copy_from_slice(&v6.ip().octets());
            out[24..28].copy_from_slice(&v6.scope_id().to_ne_bytes());
            (out, 28)
        }
    }
}

#[cfg(not(windows))]
fn raw_udp(bind: SocketAddr) -> std::io::Result<StdUdp> {
    StdUdp::bind(bind)
}
