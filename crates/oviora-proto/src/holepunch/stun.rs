//! STUN client pieces of `stun.h` (Oviora): binding request / response, server order, NAT port
//! allocation analysis (`stun_port_allocation_test` decision part) and the optional server lists.

use super::HpError;
use std::net::{Ipv4Addr, Ipv6Addr};

/// `STUN_MAGIC_COOKIE`
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
/// `STUN_HEADER_SIZE`
pub const STUN_HEADER_SIZE: usize = 20;
/// `STUN_MAX_TARGETS`
pub const STUN_MAX_TARGETS: usize = 32;
/// `STUN_HOST_MAX`
pub const STUN_HOST_MAX: usize = 256;
/// `STUN_REPLY_TIMEOUT_SEC`
pub const STUN_REPLY_TIMEOUT_SEC: u64 = 2;
/// `STUN_RESOLVE_BUDGET_MS`
pub const STUN_RESOLVE_BUDGET_MS: u64 = 2500;
/// `STUN_RESOLVE_BUDGET_CACHED_MS`
pub const STUN_RESOLVE_BUDGET_CACHED_MS: u64 = 800;
/// `STUN_ENOUGH_SERVERS`
pub const STUN_ENOUGH_SERVERS: usize = 5;
/// `STUN_RESOLVE_MIN_WAIT_MS`
pub const STUN_RESOLVE_MIN_WAIT_MS: u64 = 300;

/// `STUN_SERVERS_BUILTIN`, in order.
pub const STUN_SERVERS_BUILTIN: [(&str, u16); 10] = [
    ("stun.l.google.com", 19302),
    ("stun.cloudflare.com", 3478),
    ("stun.nextcloud.com", 3478),
    ("stun.moonlight-stream.org", 3478),
    ("global.stun.twilio.com", 3478),
    ("stun1.l.google.com", 19302),
    ("stun2.l.google.com", 19302),
    ("stun3.l.google.com", 19302),
    ("stun4.l.google.com", 19302),
    ("stun.nextcloud.com", 443),
];

/// `StunServer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StunServer {
    /// host name
    pub host: String,
    /// port
    pub port: u16,
}

/// Binding request with the given transaction id.
pub fn build_binding_request(transaction_id: &[u8; 12]) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[0..2].copy_from_slice(&1u16.to_be_bytes());
    b[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    b[8..20].copy_from_slice(transaction_id);
    b
}

/// Result of `stun_parse_binding_response`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StunResponse {
    /// Valid answer to this request: mapped address (inet_ntop format) and port.
    Mapped {
        /// address string
        addr: String,
        /// port
        port: u16,
    },
    /// A valid response for another transaction (late reply): skip it.
    OtherTransaction,
    /// Broken response.
    Invalid,
}

/// Windows `inet_ntop(AF_INET6)` format (RFC 5952 compression, `::a.b.c.d` / `::ffff:a.b.c.d`).
pub fn format_ipv6(o: &[u8; 16]) -> String {
    let w: Vec<u16> = (0..8).map(|i| u16::from_be_bytes([o[2 * i], o[2 * i + 1]])).collect();
    if w[0..5].iter().all(|&x| x == 0) && (w[5] == 0xffff || (w[5] == 0 && w[6] != 0)) {
        let v4 = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
        return if w[5] == 0xffff { format!("::ffff:{v4}") } else { format!("::{v4}") };
    }
    Ipv6Addr::from(*o).to_string()
}

/// `stun_parse_binding_response`.
pub fn parse_binding_response(resp: &[u8], request: &[u8; 20]) -> StunResponse {
    let n = resp.len();
    if n < STUN_HEADER_SIZE || resp[0..2] != [0x01, 0x01] {
        return StunResponse::Invalid;
    }
    let expected = u16::from_be_bytes([resp[2], resp[3]]) as usize + STUN_HEADER_SIZE;
    if n != expected || resp[4..8] != STUN_MAGIC_COOKIE.to_be_bytes() {
        return StunResponse::Invalid;
    }
    if resp[8..20] != request[8..20] {
        return StunResponse::OtherTransaction;
    }
    let mut pos = STUN_HEADER_SIZE;
    while pos + 4 <= n {
        let t = u16::from_be_bytes([resp[pos], resp[pos + 1]]);
        let l = u16::from_be_bytes([resp[pos + 2], resp[pos + 3]]) as usize;
        if l > n - pos - 4 {
            return StunResponse::Invalid;
        }
        if t != 0x0001 && t != 0x0020 {
            pos += 4 + ((l + 3) & !3);
            continue;
        }
        if l < 8 {
            return StunResponse::Invalid;
        }
        let xored = t == 0x0020;
        let family = resp[pos + 5];
        let raw_port = u16::from_be_bytes([resp[pos + 6], resp[pos + 7]]);
        let port = if xored { raw_port ^ 0x2112 } else { raw_port };
        return match family {
            1 if l == 8 => {
                let mut a = [resp[pos + 8], resp[pos + 9], resp[pos + 10], resp[pos + 11]];
                if xored {
                    for (i, b) in a.iter_mut().enumerate() {
                        *b ^= STUN_MAGIC_COOKIE.to_be_bytes()[i];
                    }
                }
                StunResponse::Mapped { addr: Ipv4Addr::from(a).to_string(), port }
            }
            2 if l == 20 => {
                let mut a = [0u8; 16];
                a.copy_from_slice(&resp[pos + 8..pos + 24]);
                if xored {
                    for (i, b) in a.iter_mut().enumerate() {
                        *b ^= request[4 + i];
                    }
                }
                StunResponse::Mapped { addr: format_ipv6(&a), port }
            }
            _ => StunResponse::Invalid,
        };
    }
    StunResponse::Invalid
}

/// `stun_collect_targets` name order before DNS: the server that answered last (IPv4 only), the built-in
/// servers, then `extra`; empty hosts, port 0 and names of 256+ bytes skipped, case-insensitive
/// duplicates (same port) dropped, at most 32. After resolving, targets with an equal address+port
/// are asked once (keep the first) and names that resolve neither now nor from the cache are dropped.
pub fn stun_target_names(last_good: Option<(&str, u16)>, extra: &[StunServer], ipv4: bool) -> Vec<(String, u16)> {
    let mut names: Vec<(String, u16)> = Vec::new();
    let add = |host: &str, port: u16, names: &mut Vec<(String, u16)>| {
        if names.len() >= STUN_MAX_TARGETS || host.is_empty() || port == 0 || host.len() >= STUN_HOST_MAX {
            return;
        }
        if names.iter().any(|(h, p)| *p == port && h.eq_ignore_ascii_case(host)) {
            return;
        }
        names.push((host.to_string(), port));
    };
    if ipv4 && let Some((h, p)) = last_good {
        add(h, p, &mut names);
    }
    for (h, p) in STUN_SERVERS_BUILTIN {
        add(h, p, &mut names);
    }
    for s in extra {
        add(&s.host, s.port, &mut names);
    }
    names
}

/// Outcome of the NAT allocation test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StunAllocation {
    /// External address to advertise.
    pub addr: String,
    /// Predicted external port.
    pub port: u16,
    /// `allocation_increment`.
    pub increment: i32,
    /// `random_allocation` set to true (C only ever sets it, never clears it).
    pub random: bool,
}

/// Decision part of `stun_port_allocation_test`: `results` are the answers in query order
/// (unanswered = port 0, dropped like the C slot logic; at most the first 4 non-zero answers count).
/// `None` when no server answered.
pub fn stun_allocation_from_results(results: &[(String, u16)]) -> Option<StunAllocation> {
    let got: Vec<&(String, u16)> = results.iter().filter(|(_, p)| *p != 0).take(4).collect();
    let mut random = false;
    let a = |i: usize| got[i].0.as_str();
    let p = |i: usize| got[i].1 as i32;
    let mut inc: i32;
    let port: u16;
    let addr: String;
    // "different increments" rule used in several branches
    let mut diff = |inc0: &mut i32, inc1: i32| {
        if inc1 != *inc0 {
            random = true;
            if *inc0 == 0 {
                *inc0 = inc1;
            }
        }
    };
    match got.len() {
        0 => return None,
        1 => {
            addr = a(0).into();
            port = p(0) as u16;
            inc = 0;
        }
        2 => {
            addr = a(1).into();
            inc = if a(0) != a(1) { 0 } else { p(1) - p(0) };
            port = (p(1) + 2 * inc) as u16;
        }
        3 => {
            addr = a(2).into();
            if a(0) != a(1) {
                inc = if a(0) == a(2) {
                    (p(2) - p(0)) / 2
                } else if a(1) == a(2) {
                    p(2) - p(1)
                } else {
                    0
                };
            } else if a(0) != a(2) {
                inc = p(1) - p(0);
            } else {
                inc = p(1) - p(0);
                diff(&mut inc, p(2) - p(1));
            }
            port = (p(2) + inc) as u16;
        }
        _ => {
            addr = a(3).into();
            port = p(3) as u16;
            if a(0) != a(1) {
                if a(0) == a(2) || a(0) == a(3) {
                    if a(0) == a(3) {
                        if a(0) == a(2) {
                            inc = p(3) - p(2);
                            diff(&mut inc, (p(2) - p(0)) / 2);
                        } else {
                            inc = (p(3) - p(0)) / 4;
                        }
                    } else {
                        inc = (p(2) - p(0)) / 2;
                    }
                } else if a(1) == a(2) || a(1) == a(3) {
                    if a(1) == a(3) {
                        if a(1) == a(2) {
                            inc = p(3) - p(2);
                            diff(&mut inc, p(2) - p(1));
                        } else {
                            inc = (p(3) - p(0)) / 4;
                        }
                    } else {
                        inc = (p(2) - p(0)) / 2;
                    }
                } else if a(2) == a(3) {
                    inc = p(2) - p(3);
                } else {
                    inc = 0;
                }
            } else if a(1) != a(2) {
                inc = p(1) - p(0);
                if a(1) == a(3) {
                    diff(&mut inc, (p(3) - p(1)) / 2);
                }
            } else if a(2) != a(3) {
                inc = p(1) - p(0);
                diff(&mut inc, p(2) - p(1));
            } else {
                let i0 = (p(1) - p(0)) as u16;
                let i1 = (p(2) - p(1)) as u16;
                let i2 = (p(3) - p(2)) as u16;
                inc = if i0 == i1 && i1 == i2 || i0 == i1 || i0 == i2 {
                    i0 as i32
                } else if i1 == i2 {
                    i1 as i32
                } else {
                    random = true;
                    if i0 != 0 { i0 as i32 } else { i1 as i32 }
                };
            }
        }
    }
    Some(StunAllocation { addr, port, increment: inc, random })
}

fn strtol16bit(s: &[u8]) -> u16 {
    // MSVC strtol (32-bit long) then truncated to uint16_t
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    let mut v: i64 = 0;
    let mut any = false;
    while i < s.len() && s[i].is_ascii_digit() {
        any = true;
        if v <= i32::MAX as i64 + 1 {
            v = v * 10 + (s[i] - b'0') as i64;
        }
        i += 1;
    }
    if !any {
        return 0;
    }
    let v = if neg { -v } else { v };
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u16
}

fn strtok_all(s: &[u8], delim: u8) -> Vec<&[u8]> {
    s.split(|&b| b == delim).filter(|t| !t.is_empty()).collect()
}

/// `get_stun_servers` IPv4 list parsing (`host:port` lines): at most 10 lines shorter than 259 bytes;
/// a line without a port stops with `InvalidData`, keeping the servers before it (as C does).
pub fn parse_stun_host_list(text: &[u8]) -> (Vec<StunServer>, Option<HpError>) {
    let lines: Vec<&[u8]> = strtok_all(super::jsonc::cstr(text), b'\n').into_iter().filter(|l| l.len() < 259).take(10).collect();
    let mut out = Vec::new();
    for l in lines {
        let toks = strtok_all(l, b':');
        if toks.len() < 2 {
            return (out, Some(HpError::InvalidData));
        }
        out.push(StunServer { host: String::from_utf8_lossy(toks[0]).into_owned(), port: strtol16bit(toks[1]) });
    }
    (out, None)
}

/// `get_stun_servers` IPv6 list parsing (`[addr]:port` lines; only used with ENABLE_IPV6).
pub fn parse_stun_host_list_ipv6(text: &[u8]) -> (Vec<StunServer>, Option<HpError>) {
    let lines: Vec<&[u8]> = strtok_all(super::jsonc::cstr(text), b'\n')
        .into_iter()
        .filter(|l| l[0] == b'[' && l.len() - 1 < 47)
        .take(10)
        .collect();
    let mut out = Vec::new();
    for l in lines {
        let toks = strtok_all(&l[1..], b']');
        if toks.len() < 2 {
            return (out, Some(HpError::InvalidData));
        }
        out.push(StunServer { host: String::from_utf8_lossy(toks[0]).into_owned(), port: strtol16bit(&toks[1][1..]) });
    }
    (out, None)
}
