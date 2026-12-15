//! PS4/PS5 LAN discovery and wakeup packet codec, plus a pure sans-IO host tracker.
//!
//! Mirrors `discovery.c` and `discoveryservice.c` without performing any socket I/O.
//! Enable the `tokio-udp` feature for the thin async UDP client in [`client`].

#[cfg(feature = "tokio-udp")]
pub mod client;

use std::net::IpAddr;

use crate::http::parse_http_response;
use crate::types::{ProtoError, Target, parse_c_atoi, parse_c_ulong_base0};

/// UDP destination port for PS4 discovery and wakeup packets.
pub const DISCOVERY_PORT_PS4: u16 = 987;

/// Protocol version header for PS4 discovery and wakeup packets.
pub const DISCOVERY_PROTOCOL_VERSION_PS4: &str = "00020020";

/// UDP destination port for PS5 discovery and wakeup packets.
pub const DISCOVERY_PORT_PS5: u16 = 9302;

/// Protocol version header for PS5 discovery and wakeup packets.
pub const DISCOVERY_PROTOCOL_VERSION_PS5: &str = "00030010";

/// First local UDP port attempted when binding a discovery socket.
pub const DISCOVERY_PORT_LOCAL_MIN: u16 = 9303;

/// Last local UDP port attempted before falling back to an ephemeral port (`0`).
pub const DISCOVERY_PORT_LOCAL_MAX: u16 = 9319;

/// Discovery request command kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoveryCmd {
    Search,
    Wakeup,
}

/// Outgoing PS4/PS5 discovery or wakeup packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryPacket {
    pub cmd: DiscoveryCmd,
    pub protocol_version: String,
    /// Wakeup credential (the console's registration key interpreted as hexadecimal).
    pub user_credential: u64,
}

impl DiscoveryPacket {
    /// Builds a PS4 `SRCH` discovery packet.
    pub fn search_ps4() -> Self {
        Self {
            cmd: DiscoveryCmd::Search,
            protocol_version: DISCOVERY_PROTOCOL_VERSION_PS4.to_owned(),
            user_credential: 0,
        }
    }

    /// Builds a PS5 `SRCH` discovery packet.
    pub fn search_ps5() -> Self {
        Self {
            cmd: DiscoveryCmd::Search,
            protocol_version: DISCOVERY_PROTOCOL_VERSION_PS5.to_owned(),
            user_credential: 0,
        }
    }

    /// Builds a PS4 `WAKEUP` packet for `user_credential`.
    pub fn wakeup_ps4(user_credential: u64) -> Self {
        Self {
            cmd: DiscoveryCmd::Wakeup,
            protocol_version: DISCOVERY_PROTOCOL_VERSION_PS4.to_owned(),
            user_credential,
        }
    }

    /// Builds a PS5 `WAKEUP` packet for `user_credential`.
    pub fn wakeup_ps5(user_credential: u64) -> Self {
        Self {
            cmd: DiscoveryCmd::Wakeup,
            protocol_version: DISCOVERY_PROTOCOL_VERSION_PS5.to_owned(),
            user_credential,
        }
    }

    /// Formats the packet text (without trailing NUL), matching `chiaki_discovery_packet_fmt`.
    pub fn format(&self) -> Result<String, ProtoError> {
        format_packet(self)
    }

    /// Encodes the packet to UDP wire bytes (including the trailing NUL byte sent by the reference client).
    pub fn encode_wire(&self) -> Result<Vec<u8>, ProtoError> {
        encode_packet_wire(self)
    }
}

/// Formats a discovery or wakeup packet text (without trailing NUL), matching `chiaki_discovery_packet_fmt`.
pub fn format_packet(packet: &DiscoveryPacket) -> Result<String, ProtoError> {
    if packet.protocol_version.is_empty() {
        return Err(ProtoError::InvalidData);
    }
    match packet.cmd {
        DiscoveryCmd::Search => Ok(format!(
            "SRCH * HTTP/1.1\ndevice-discovery-protocol-version:{}\n",
            packet.protocol_version
        )),
        DiscoveryCmd::Wakeup => Ok(format!(
            "WAKEUP * HTTP/1.1\n\
             client-type:vr\n\
             auth-type:R\n\
             model:w\n\
             app-type:r\n\
             user-credential:{}\n\
             device-discovery-protocol-version:{}\n",
            packet.user_credential, packet.protocol_version
        )),
    }
}

/// Formats a discovery/wakeup packet and appends the trailing NUL byte transmitted on UDP.
pub fn encode_packet_wire(packet: &DiscoveryPacket) -> Result<Vec<u8>, ProtoError> {
    let mut bytes = format_packet(packet)?.into_bytes();
    bytes.push(0);
    Ok(bytes)
}

/// Parses a NUL-padded ASCII hexadecimal `rp_regist_key` into the `u64` wakeup credential.
pub fn wakeup_credential_from_regist_key(regist_key: &[u8]) -> Result<u64, ProtoError> {
    let end = regist_key
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(regist_key.len());
    if end == 0 {
        return Err(ProtoError::InvalidData);
    }
    let hex = std::str::from_utf8(&regist_key[..end]).map_err(|_| ProtoError::InvalidData)?;
    u64::from_str_radix(hex, 16).map_err(|_| ProtoError::InvalidData)
}

/// Power state reported by a discovered console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HostState {
    #[default]
    Unknown,
    Ready,
    Standby,
}

impl HostState {
    /// Returns the canonical lowercase state string (`"ready"`, `"standby"`, `"unknown"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Standby => "standby",
            Self::Unknown => "unknown",
        }
    }
}

/// Parsed console descriptor returned from a `SRCH` discovery response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveryHost {
    pub state: HostState,
    pub host_request_port: u16,
    pub host_addr: Option<String>,
    pub system_version: Option<String>,
    pub device_discovery_protocol_version: Option<String>,
    pub host_name: Option<String>,
    pub host_type: Option<String>,
    pub host_id: Option<String>,
    pub running_app_titleid: Option<String>,
    pub running_app_name: Option<String>,
}

impl DiscoveryHost {
    /// Returns true if the console reports the PS5 discovery protocol version (`"00030010"`).
    pub fn is_ps5(&self) -> bool {
        self.device_discovery_protocol_version.as_deref() == Some(DISCOVERY_PROTOCOL_VERSION_PS5)
    }

    /// Translates `system_version` + protocol version into a [`Target`] matching
    /// `chiaki_discovery_host_system_version_target`.
    pub fn system_version_target(&self) -> Target {
        let version = self
            .system_version
            .as_deref()
            .map(parse_c_atoi)
            .unwrap_or(0);
        let is_ps5 = self.is_ps5();

        if version >= 8_050_001 && is_ps5 {
            return Target::Ps5_1;
        }
        if version >= 8_050_000 && is_ps5 {
            return Target::Ps5Unknown;
        }
        if version >= 8_000_000 {
            return Target::Ps4_10;
        }
        if version >= 7_000_000 {
            return Target::Ps4_9;
        }
        if version > 0 {
            return Target::Ps4_8;
        }
        Target::Ps4Unknown
    }
}

/// Parses a raw UDP `SRCH` response datagram into a [`DiscoveryHost`].
///
/// Mirrors `chiaki_discovery_srch_response_parse`.
pub fn parse_search_response(
    buf: &[u8],
    sender_addr: Option<IpAddr>,
) -> Result<DiscoveryHost, ProtoError> {
    let http_resp = parse_http_response(buf)?;

    let state = match http_resp.code {
        200 => HostState::Ready,
        620 => HostState::Standby,
        _ => HostState::Unknown,
    };

    let mut host = DiscoveryHost {
        state,
        host_addr: sender_addr.map(|ip| ip.to_string()),
        ..DiscoveryHost::default()
    };

    // Iterate in reverse wire order to match the C linked list (which prepends each header).
    for header in http_resp.headers.iter().rev() {
        match header.key.as_str() {
            "system-version" => host.system_version = Some(header.value.clone()),
            "device-discovery-protocol-version" => {
                host.device_discovery_protocol_version = Some(header.value.clone());
            }
            "host-request-port" => {
                host.host_request_port = parse_c_ulong_base0(&header.value) as u16;
            }
            "host-name" => host.host_name = Some(header.value.clone()),
            "host-type" => host.host_type = Some(header.value.clone()),
            "host-id" => host.host_id = Some(header.value.clone()),
            "running-app-titleid" => host.running_app_titleid = Some(header.value.clone()),
            "running-app-name" => host.running_app_name = Some(header.value.clone()),
            _ => {}
        }
    }

    Ok(host)
}

/// Pure sans-IO state tracker for periodic discovery pings, mirroring `discoveryservice.c`.
#[derive(Debug, Clone)]
pub struct DiscoveryTracker {
    hosts_max: usize,
    host_drop_pings: u64,
    ping_index: u64,
    hosts: Vec<DiscoveryHost>,
    last_ping_indices: Vec<u64>,
}

impl DiscoveryTracker {
    /// Creates a new tracker holding up to `hosts_max` consoles and dropping any console
    /// that has not responded for more than `host_drop_pings` pings.
    pub fn new(hosts_max: usize, host_drop_pings: u64) -> Self {
        Self {
            hosts_max,
            host_drop_pings,
            ping_index: 0,
            hosts: Vec::with_capacity(hosts_max),
            last_ping_indices: Vec::with_capacity(hosts_max),
        }
    }

    /// Current ping counter.
    #[inline]
    pub const fn ping_index(&self) -> u64 {
        self.ping_index
    }

    /// Currently active discovered consoles.
    #[inline]
    pub fn hosts(&self) -> &[DiscoveryHost] {
        &self.hosts
    }

    /// Advances the ping counter and drops stale hosts. Returns `true` if any host was removed.
    pub fn advance_ping(&mut self) -> bool {
        self.ping_index = self.ping_index.saturating_add(1);
        let mut changed = false;
        let mut i = 0;
        while i < self.hosts.len() {
            if self.last_ping_indices[i].saturating_add(self.host_drop_pings) >= self.ping_index {
                i += 1;
                continue;
            }
            self.hosts.remove(i);
            self.last_ping_indices.remove(i);
            changed = true;
        }
        changed
    }

    /// Incorporates a newly received console response. Returns `true` if the tracked list changed.
    pub fn on_host_received(&mut self, host: DiscoveryHost) -> bool {
        let Some(ref incoming_id) = host.host_id else {
            return false;
        };

        if let Some(idx) = self
            .hosts
            .iter()
            .position(|existing| existing.host_id.as_deref() == Some(incoming_id.as_str()))
        {
            self.last_ping_indices[idx] = self.ping_index;
            if self.hosts[idx] != host {
                self.hosts[idx] = host;
                return true;
            }
            return false;
        }

        if self.hosts.len() >= self.hosts_max {
            return false;
        }

        self.hosts.push(host);
        self.last_ping_indices.push(self.ping_index);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn format_srch_and_wakeup() {
        let srch = DiscoveryPacket::search_ps5();
        assert_eq!(
            srch.format().unwrap(),
            "SRCH * HTTP/1.1\ndevice-discovery-protocol-version:00030010\n"
        );
        let wire = srch.encode_wire().unwrap();
        assert_eq!(wire.last(), Some(&0u8));

        let wake = DiscoveryPacket::wakeup_ps5(0x0123_4567);
        assert_eq!(
            wake.format().unwrap(),
            "WAKEUP * HTTP/1.1\n\
             client-type:vr\n\
             auth-type:R\n\
             model:w\n\
             app-type:r\n\
             user-credential:19088743\n\
             device-discovery-protocol-version:00030010\n"
        );
    }

    #[test]
    fn parse_ps5_ready_and_standby() {
        let raw = b"HTTP/1.1 200 Ok\n\
            host-id:112233445566\n\
            host-type:PS5\n\
            host-name:PS5-Test\n\
            host-request-port:997\n\
            device-discovery-protocol-version:00030010\n\
            system-version:09000001\n\
            running-app-titleid:PPSA01234\n\
            running-app-name:Demo Game\n";
        let host = parse_search_response(raw, Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)))).unwrap();
        assert_eq!(host.state, HostState::Ready);
        assert!(host.is_ps5());
        assert_eq!(host.system_version_target(), Target::Ps5_1);
        assert_eq!(host.host_request_port, 997);
        assert_eq!(host.host_addr.as_deref(), Some("192.168.1.50"));
        assert_eq!(host.host_id.as_deref(), Some("112233445566"));
        assert_eq!(host.host_name.as_deref(), Some("PS5-Test"));
        assert_eq!(host.running_app_titleid.as_deref(), Some("PPSA01234"));
        assert_eq!(host.running_app_name.as_deref(), Some("Demo Game"));
    }

    #[test]
    fn tracker_inserts_updates_and_expires() {
        let mut tracker = DiscoveryTracker::new(2, 2);
        let mut h = DiscoveryHost {
            state: HostState::Standby,
            host_id: Some("AABB".to_owned()),
            host_name: Some("PS5".to_owned()),
            ..DiscoveryHost::default()
        };
        assert!(tracker.on_host_received(h.clone()));
        // Identical repeat does not report change.
        assert!(!tracker.on_host_received(h.clone()));
        // State transition reports change.
        h.state = HostState::Ready;
        assert!(tracker.on_host_received(h));
        // Advance 2 pings: still alive (0 + 2 >= 2).
        assert!(!tracker.advance_ping());
        assert!(!tracker.advance_ping());
        assert_eq!(tracker.hosts().len(), 1);
        // 3rd ping drops it (0 + 2 < 3).
        assert!(tracker.advance_ping());
        assert!(tracker.hosts().is_empty());
    }
}
