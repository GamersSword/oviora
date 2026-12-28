//! This PC's name and its address on the home network, and the finder's socket.
#![allow(unsafe_code)]

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};

use socket2::{Domain, Protocol, Socket, Type};

/// The finder's UDP socket; the port may be shared with another running copy
pub(crate) fn finder_socket(ip: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddrV4::new(ip, port).into())?;
    Ok(s.into())
}

/// The first 64 UTF-16 units of the host name
pub(crate) fn pc_name() -> String {
    let units: Vec<u16> = host_name().encode_utf16().take(64).collect();
    String::from_utf16_lossy(&units)
}

/// One IPv4 address of an adapter that is up and not the loopback
struct Candidate {
    /// The adapter's name in Windows ("Wi-Fi", "vEthernet (WSL)")
    adapter: String,
    /// Ethernet or Wi-Fi
    physical: bool,
    ip: Ipv4Addr,
}

fn virtual_adapter(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["vethernet", "virtual", "vmware", "wsl", "hyper-v", "vpn"].iter().any(|w| lower.contains(w)) || name.contains("TAP")
}

/// A private IPv4 of a working Wi-Fi or Ethernet adapter, the virtual ones (Hyper-V, WSL, VirtualBox, VMware,
/// VPNs) last; the first of equals
fn best(all: &[Candidate]) -> Option<Ipv4Addr> {
    let mut found: Option<(u8, Ipv4Addr)> = None;
    for c in all.iter().filter(|c| !c.ip.is_loopback() && !c.ip.is_link_local()) {
        let score = u8::from(c.ip.is_private()) * 4 + u8::from(!virtual_adapter(&c.adapter)) * 2 + u8::from(c.physical);
        if found.is_none_or(|(s, _)| score > s) {
            found = Some((score, c.ip));
        }
    }
    found.map(|(_, ip)| ip)
}

pub(crate) fn home_address() -> Option<Ipv4Addr> {
    best(&adapters())
}

#[cfg(windows)]
fn host_name() -> String {
    use windows_sys::Win32::Networking::WinSock::GetHostNameW;
    let mut buf = [0u16; 256];
    // SAFETY: the buffer and its length in characters; Winsock is up (the server's sockets are open)
    if unsafe { GetHostNameW(buf.as_mut_ptr(), buf.len() as i32) } != 0 {
        return std::env::var("COMPUTERNAME").unwrap_or_default();
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(windows)]
fn adapters() -> Vec<Candidate> {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const ETHERNET: u32 = 6;
    const LOOPBACK: u32 = 24;
    const WIFI: u32 = 71;
    let mut out = Vec::new();
    let mut size: u32 = 32 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    let mut code = ERROR_BUFFER_OVERFLOW;
    for _ in 0..4 {
        if code != ERROR_BUFFER_OVERFLOW {
            break;
        }
        buf = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer holds `size` bytes, aligned for the structure
        code = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                GAA_FLAG_INCLUDE_ALL_INTERFACES | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_MULTICAST,
                std::ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
    }
    if code != 0 {
        return out;
    }
    let mut adapter = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !adapter.is_null() {
        // SAFETY: the list Windows built inside `buf`, which outlives this loop
        let a = unsafe { &*adapter };
        adapter = a.Next;
        if a.OperStatus != IfOperStatusUp || a.IfType == LOOPBACK {
            continue;
        }
        let name = if a.FriendlyName.is_null() {
            String::new()
        } else {
            // SAFETY: a zero-terminated UTF-16 string inside `buf`
            unsafe {
                let len = (0..).take_while(|&i| *a.FriendlyName.add(i) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(a.FriendlyName, len))
            }
        };
        let mut entry = a.FirstUnicastAddress;
        while !entry.is_null() {
            // SAFETY: as above; an AF_INET address is a SOCKADDR_IN
            let e = unsafe { &*entry };
            entry = e.Next;
            let sa = e.Address.lpSockaddr;
            if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                let raw = unsafe { (*sa.cast::<SOCKADDR_IN>()).sin_addr.S_un.S_addr };
                out.push(Candidate {
                    adapter: name.clone(),
                    physical: matches!(a.IfType, ETHERNET | WIFI),
                    ip: Ipv4Addr::from(u32::from_be(raw)),
                });
            }
        }
    }
    out
}

#[cfg(not(windows))]
fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Off Windows: the address the default route leaves from (nothing is sent)
#[cfg(not(windows))]
fn adapters() -> Vec<Candidate> {
    let ip = UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        s.connect("192.0.2.1:9")?;
        s.local_addr()
    });
    match ip {
        Ok(std::net::SocketAddr::V4(a)) => vec![Candidate { adapter: String::new(), physical: true, ip: *a.ip() }],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(adapter: &str, physical: bool, ip: [u8; 4]) -> Candidate {
        Candidate { adapter: adapter.into(), physical, ip: ip.into() }
    }

    #[test]
    fn home_network_first() {
        let wsl = || c("vEthernet (WSL)", true, [172, 20, 0, 1]);
        let wifi = || c("Wi-Fi", true, [192, 168, 1, 20]);
        assert_eq!(best(&[wsl(), wifi()]), Some([192, 168, 1, 20].into()));
        assert_eq!(best(&[wifi(), c("Ethernet", true, [10, 0, 0, 5])]), Some([192, 168, 1, 20].into()));
        assert_eq!(best(&[c("Mobil", false, [100, 70, 1, 2]), wsl()]), Some([172, 20, 0, 1].into()));
        assert_eq!(best(&[c("Ethernet", true, [169, 254, 3, 3]), c("x", true, [127, 0, 0, 1])]), None);
        assert!(virtual_adapter("OpenVPN TAP") && virtual_adapter("TAP-Windows") && !virtual_adapter("tape"));
    }

    #[test]
    fn home_address_is_one_a_phone_can_reach() {
        // None on a PC without a network
        let ip = home_address();
        println!("home address: {ip:?}");
        assert!(ip.is_none_or(|ip| !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified()));
    }

    #[test]
    fn this_pc_has_a_name() {
        let _winsock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let name = pc_name();
        assert!(!name.is_empty() && name.encode_utf16().count() <= 64);
    }
}
