//! 88-byte hole punching packets (`check_candidates`, `send_response_ps`, `send_responseto_ps`,
//! `receive_request_send_response_ps`), selected candidate mapping, and the offer candidate list of
//! `holepunch_session_create_offer`.

use super::HpError;
use super::message::{Candidate, CandidateType};
use std::net::{Ipv4Addr, Ipv6Addr};

/// Packet size.
pub const PUNCH_PACKET_SIZE: usize = 88;
/// `MSG_TYPE_REQ`
pub const MSG_TYPE_REQ: u32 = 0x0600_0000;
/// `MSG_TYPE_RESP`
pub const MSG_TYPE_RESP: u32 = 0x0700_0000;
/// `EXTRA_CANDIDATE_ADDRESSES`
pub const EXTRA_CANDIDATE_ADDRESSES: usize = 3;
/// `RANDOM_ALLOCATION_GUESSES_NUMBER` (default port guesses)
pub const RANDOM_ALLOCATION_GUESSES_NUMBER: usize = 75;
/// `RANDOM_ALLOCATION_SOCKS_NUMBER` (default probing sockets)
pub const RANDOM_ALLOCATION_SOCKS_NUMBER: usize = 250;

/// Ids both sides put in the packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PunchIds {
    /// `hashed_id_local`
    pub hashed_id_local: [u8; 20],
    /// `hashed_id_console` (from the console's OFFER)
    pub hashed_id_console: [u8; 20],
    /// `sid_local`
    pub sid_local: u16,
    /// `sid_console`
    pub sid_console: u16,
}

fn header(ids: &PunchIds, msg_type: u32) -> [u8; 88] {
    let mut b = [0u8; 88];
    b[0..4].copy_from_slice(&msg_type.to_be_bytes());
    b[0x04..0x18].copy_from_slice(&ids.hashed_id_local);
    b[0x24..0x38].copy_from_slice(&ids.hashed_id_console);
    b[0x44..0x46].copy_from_slice(&ids.sid_local.to_be_bytes());
    b[0x46..0x48].copy_from_slice(&ids.sid_console.to_be_bytes());
    b
}

/// The request `check_candidates` sends to every console candidate (`request_id`: 5 random bytes).
pub fn build_request(ids: &PunchIds, request_id: &[u8; 5]) -> [u8; 88] {
    let mut b = header(ids, MSG_TYPE_REQ);
    b[0x4b..0x50].copy_from_slice(request_id);
    b
}

/// `inet_pton` of the candidate address as the C code chooses the family (a '.' anywhere → IPv4).
fn candidate_addr_bytes(addr: &str) -> Option<[u8; 4]> {
    if addr.contains('.') {
        // inet_pton(AF_INET): exactly four decimal parts 0..255 (MSVC rejects leading zeros)
        let parts: Vec<&str> = addr.split('.').collect();
        if parts.len() != 4 {
            return None;
        }
        let mut o = [0u8; 4];
        for (i, p) in parts.iter().enumerate() {
            if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) || (p.len() > 1 && p.starts_with('0')) {
                return None;
            }
            let v: u32 = p.parse().ok()?;
            if v > 255 {
                return None;
            }
            o[i] = v as u8;
        }
        Some(o)
    } else {
        let a: Ipv6Addr = addr.parse().ok()?;
        let o = a.octets();
        Some([o[0], o[1], o[2], o[3]])
    }
}

/// `send_response_ps` / `send_responseto_ps`: the response to a console `request`. Bytes 0x50..0x56
/// carry the sids XORed with the console address (first 4 bytes) and port. `InvalidData` when the
/// candidate address does not parse.
pub fn build_response(ids: &PunchIds, request: &[u8; 88], candidate: &Candidate) -> Result<[u8; 88], HpError> {
    let mut b = header(ids, MSG_TYPE_RESP);
    b[0x4b..0x50].copy_from_slice(&request[0x4b..0x50]);
    let a = candidate_addr_bytes(&candidate.addr).ok_or(HpError::InvalidData)?;
    let port = candidate.port.to_be_bytes();
    b[0x50..0x52].copy_from_slice(&ids.sid_local.to_be_bytes());
    b[0x52..0x54].copy_from_slice(&ids.sid_console.to_be_bytes());
    b[0x54..0x56].copy_from_slice(&ids.sid_local.to_be_bytes());
    for i in 0..4 {
        b[0x50 + i] ^= a[i];
    }
    b[0x54] ^= port[0];
    b[0x55] ^= port[1];
    Ok(b)
}

/// Kind of a received punch packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PunchPacket {
    /// Not 88 bytes.
    BadSize,
    /// A request from the console (answer it with [`build_response`]).
    Request,
    /// A response; `matches` = request id equal to ours.
    Response {
        /// request id at 0x4b equals the expected one
        matches: bool,
    },
    /// Other message type.
    BadType(u32),
}

/// Classifies a packet received in `check_candidates` (`expected_request_id`: the id of the request
/// the response should answer).
pub fn classify_packet(data: &[u8], expected_request_id: &[u8; 5]) -> PunchPacket {
    if data.len() != PUNCH_PACKET_SIZE {
        return PunchPacket::BadSize;
    }
    let t = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    match t {
        MSG_TYPE_REQ => PunchPacket::Request,
        MSG_TYPE_RESP => PunchPacket::Response { matches: &data[0x4b..0x50] == expected_request_id },
        other => PunchPacket::BadType(other),
    }
}

/// What `receive_request_send_response_ps` does with one received packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowupAction {
    /// Answer with [`build_response`] and keep waiting.
    Respond,
    /// An extra response: ignore, keep waiting.
    Ignore,
    /// Stop with this error (`Network` wrong size, `Unknown` wrong type).
    Fail(HpError),
}

/// The decision of `receive_request_send_response_ps` (`len` = what `recv` into the 88-byte buffer
/// returned; a failed `recv` is skipped by the caller without calling this).
pub fn followup_action(data: &[u8], len: usize) -> FollowupAction {
    if len != PUNCH_PACKET_SIZE || data.len() < 4 {
        return FollowupAction::Fail(HpError::Network);
    }
    match u32::from_be_bytes([data[0], data[1], data[2], data[3]]) {
        MSG_TYPE_RESP => FollowupAction::Ignore,
        MSG_TYPE_REQ => FollowupAction::Respond,
        _ => FollowupAction::Fail(HpError::Unknown),
    }
}

/// End of `receive_request_send_response_ps` on a timeout: success if at least one request was
/// answered, else `Timeout`.
pub fn followup_timeout_result(answered_any: bool) -> Result<(), HpError> {
    if answered_any { Ok(()) } else { Err(HpError::Timeout) }
}

/// A received address that is not one of the candidates becomes a DERIVED candidate (at most
/// [`EXTRA_CANDIDATE_ADDRESSES`]).
pub fn derived_candidate(addr: &str, port: u16, ipv6: bool) -> Candidate {
    Candidate {
        ctype: CandidateType::Derived,
        addr: addr.into(),
        addr_mapped: if ipv6 { "0:0:0:0:0:0:0:0" } else { "0.0.0.0" }.into(),
        port,
        port_mapped: 0,
    }
}

/// Index of the candidate with this address and port (`check_candidates` matching), if any.
pub fn find_candidate(candidates: &[Candidate], addr: &str, port: u16) -> Option<usize> {
    candidates.iter().position(|c| c.addr == addr && c.port == port)
}

/// Whether a DERIVED candidate address is private (10/8, 192.168/16, 172.16-31, fc/fd; Oviora fix:
/// prefixes compared without their NUL).
pub fn is_private_derived_addr(addr: &str) -> bool {
    if addr.contains('.') {
        if addr.starts_with("10.") || addr.starts_with("192.168.") {
            return true;
        }
        (16..32).any(|j| addr.starts_with(&format!("172.{j}.")))
    } else {
        ["FC", "fc", "FD", "fd"].iter().any(|p| addr.starts_with(p))
    }
}

/// End of `check_candidates`: the selected console candidate gets `addr_mapped`/`port_mapped` from our
/// local candidate (LOCAL or private DERIVED) or our remote candidate (`local_candidates[1]`).
pub fn finalize_selected_candidate(selected: &Candidate, local_candidates: &[Candidate; 2]) -> Candidate {
    let local = selected.ctype == CandidateType::Local
        || (selected.ctype == CandidateType::Derived && is_private_derived_addr(&selected.addr));
    let src = if local { &local_candidates[0] } else { &local_candidates[1] };
    Candidate { addr_mapped: src.addr.clone(), port_mapped: src.port, ..selected.clone() }
}

/// UPnP gateway status (`UPNPGatewayStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayStatus {
    /// not looked for yet
    Unknown,
    /// found
    Found,
    /// not found
    NotFound,
}

/// Inputs of the offer candidate list (results of the IO steps of `holepunch_session_create_offer`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferInput {
    /// Port of our bound IPv4 socket.
    pub local_port: u16,
    /// `get_client_addr_local` result ("" when it failed; used without gateway).
    pub local_addr: String,
    /// UPnP gateway status.
    pub gw_status: GatewayStatus,
    /// Gateway LAN ip (our address with a gateway).
    pub gw_lan_ip: String,
    /// `upnp_add_udp_port_mapping` succeeded.
    pub upnp_mapping_ok: bool,
    /// `get_client_addr_remote_upnp` result (only asked when the mapping worked).
    pub upnp_external_addr: Option<String>,
    /// STUN result (address, port) when asked and answered (asked only without a UPnP address).
    pub stun: Option<(String, u16)>,
    /// `stun_allocation_increment` after the STUN step.
    pub stun_allocation_increment: i32,
    /// `stun_random_allocation` after the STUN step.
    pub stun_random_allocation: bool,
    /// `force_port_guessing`.
    pub force_port_guessing: bool,
    /// `port_guessing_count`.
    pub port_guessing_count: usize,
    /// PS5 && ENABLE_IPV6 (off in the C build).
    pub ipv6_enabled: bool,
    /// IPv6 STUN result.
    pub ipv6_stun: Option<(String, u16)>,
}

/// Offer candidate list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferCandidates {
    /// The OFFER's candidates in order.
    pub candidates: Vec<Candidate>,
    /// `session->local_candidates` (local, then candidates[0]).
    pub local_candidates: [Candidate; 2],
    /// `session->client_local_ip`.
    pub client_local_ip: String,
    /// `stun_allocation_increment` afterwards (forced port guessing sets 1).
    pub stun_allocation_increment: i32,
    /// `stun_random_allocation` afterwards (forced port guessing sets true).
    pub stun_random_allocation: bool,
}

fn guess_port(base: i32, i: usize) -> u16 {
    let i = i as i32;
    let delta = if i == 0 {
        0
    } else if i % 2 == 1 {
        (i + 1) / 2
    } else {
        -(i / 2)
    };
    let mut port = base + delta;
    if port > 65535 {
        port = 49152 + (port - 65535 - 1);
    } else if port < 1024 {
        port = 65535 - (1024 - port);
    }
    port as u16
}

fn stun_cand(addr: &str, port: u16) -> Candidate {
    Candidate::new(CandidateType::Stun, addr, "0.0.0.0", port, 0)
}

/// The candidate list of `holepunch_session_create_offer` (no sockets). `Err(Unknown)` when neither UPnP
/// nor STUN gave an external address (the session's STUN allocation values then stay unchanged).
pub fn build_offer_candidates(input: &OfferInput) -> Result<OfferCandidates, HpError> {
    let mut inc = input.stun_allocation_increment;
    let mut random = input.stun_random_allocation;
    let local_addr = match input.gw_status {
        GatewayStatus::Found => input.gw_lan_ip.clone(),
        _ => input.local_addr.clone(),
    };
    let client_local_ip = local_addr.clone();
    let local = Candidate::new(CandidateType::Local, &local_addr, "0.0.0.0", input.local_port, 0);
    let mut remote = Candidate::new(CandidateType::Static, "", "", 0, 0);
    let mut have_addr = false;
    if input.gw_status == GatewayStatus::Found
        && input.upnp_mapping_ok
        && let Some(a) = &input.upnp_external_addr
    {
        have_addr = true;
        remote.addr = a.clone();
    }
    let mut cands: Vec<Candidate>;
    let remote_idx;
    let local_idx;
    if !have_addr {
        let mut stun = stun_cand("", 0);
        if let Some((a, p)) = &input.stun {
            have_addr = true;
            stun.addr = a.clone();
            stun.port = *p;
            remote.addr = a.clone();
            let stun_port = *p;
            let guesses = |n: usize| -> Vec<Candidate> {
                (0..n).map(|i| stun_cand(&stun.addr, guess_port(stun.port as i32, i))).collect()
            };
            if inc != 0 {
                if !random {
                    cands = Vec::new();
                    let mut port_check = stun.port as i32;
                    for _ in 0..8 {
                        let tmp = port_check;
                        port_check += inc;
                        if port_check < 1024 && tmp > 1024 {
                            port_check = 65535 - (1024 - port_check);
                        } else if port_check < 1 {
                            port_check += 65535;
                        } else if port_check > 65535 {
                            port_check = port_check - 65535 + 1024;
                        }
                        cands.push(stun_cand(&stun.addr, port_check as u16));
                    }
                } else {
                    cands = guesses(input.port_guessing_count);
                }
                remote_idx = cands.len();
                local_idx = cands.len() + 1;
                cands.push(remote.clone());
                cands.push(local.clone());
            } else if input.local_port == stun_port {
                cands = vec![remote.clone(), local.clone()];
                remote_idx = 0;
                local_idx = 1;
            } else if input.force_port_guessing {
                random = true;
                inc = 1;
                cands = guesses(input.port_guessing_count);
                remote_idx = cands.len();
                local_idx = cands.len() + 1;
                cands.push(remote.clone());
                cands.push(local.clone());
            } else {
                cands = vec![stun.clone(), remote.clone(), local.clone()];
                remote_idx = 1;
                local_idx = 2;
            }
        } else {
            // C keeps num_candidates = 2 over [STUN(empty), STATIC, LOCAL]; it fails below anyway
            cands = vec![stun.clone(), remote.clone()];
            remote_idx = 1;
            local_idx = 0;
        }
        if input.ipv6_enabled
            && let Some((a, p)) = &input.ipv6_stun
        {
            cands.push(stun_cand(a, *p));
        }
    } else {
        cands = vec![remote.clone(), local.clone()];
        remote_idx = 0;
        local_idx = 1;
    }
    if !have_addr {
        return Err(HpError::Unknown);
    }
    {
        let r = &mut cands[remote_idx];
        r.addr_mapped = "0.0.0.0".into();
        r.port = input.local_port;
        r.port_mapped = 0;
    }
    let local_c = cands[local_idx].clone();
    let first = cands[0].clone();
    Ok(OfferCandidates {
        candidates: cands,
        local_candidates: [local_c, first],
        client_local_ip,
        stun_allocation_increment: inc,
        stun_random_allocation: random,
    })
}

/// IPv4 helper: `true` when `addr` parses as an IPv4 address (for the caller's socket code).
pub fn is_ipv4(addr: &str) -> bool {
    addr.parse::<Ipv4Addr>().is_ok()
}
