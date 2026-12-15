//! Thin async UDP discovery/wakeup client built on `tokio`.
//!
//! Enabled via the optional `tokio-udp` feature.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::discovery::{
    DISCOVERY_PORT_LOCAL_MAX, DISCOVERY_PORT_LOCAL_MIN, DISCOVERY_PORT_PS4, DISCOVERY_PORT_PS5,
    DiscoveryHost, DiscoveryPacket, parse_search_response,
};
use crate::types::ProtoError;

/// Maximum datagram buffer size matching `discovery.c`.
const RECV_BUF_SIZE: usize = 512;

/// Thin async UDP client for sending PS4/PS5 discovery/wakeup packets and receiving responses.
#[derive(Debug)]
pub struct DiscoveryClient {
    socket: UdpSocket,
}

impl DiscoveryClient {
    /// Binds an IPv4 UDP discovery socket trying ports `9303..=9319`, then falling back to `0`.
    pub async fn bind_v4() -> io::Result<Self> {
        Self::bind_family(IpAddr::V4(Ipv4Addr::UNSPECIFIED)).await
    }

    /// Binds an IPv6 UDP discovery socket trying ports `9303..=9319`, then falling back to `0`.
    pub async fn bind_v6() -> io::Result<Self> {
        Self::bind_family(IpAddr::V6(Ipv6Addr::UNSPECIFIED)).await
    }

    /// Binds to an explicit local socket address (useful for loopback tests or specific interfaces).
    pub async fn bind_addr(addr: SocketAddr) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr).await?;
        let _ = socket.set_broadcast(true);
        Ok(Self { socket })
    }

    async fn bind_family(unspecified: IpAddr) -> io::Result<Self> {
        for port in DISCOVERY_PORT_LOCAL_MIN..=DISCOVERY_PORT_LOCAL_MAX {
            if let Ok(socket) = UdpSocket::bind(SocketAddr::new(unspecified, port)).await {
                let _ = socket.set_broadcast(true);
                return Ok(Self { socket });
            }
        }
        let socket = UdpSocket::bind(SocketAddr::new(unspecified, 0)).await?;
        let _ = socket.set_broadcast(true);
        Ok(Self { socket })
    }

    /// Returns the local address this discovery socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Encodes and sends `packet` (including trailing NUL) to `target`.
    pub async fn send_packet(
        &self,
        packet: &DiscoveryPacket,
        target: SocketAddr,
    ) -> io::Result<usize> {
        let wire = packet
            .encode_wire()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.socket.send_to(&wire, target).await
    }

    /// Sends a `SRCH` packet to `target_ip` on the standard PS4 (`987`) or PS5 (`9302`) port.
    pub async fn send_search(&self, target_ip: IpAddr, ps5: bool) -> io::Result<usize> {
        let (packet, port) = if ps5 {
            (DiscoveryPacket::search_ps5(), DISCOVERY_PORT_PS5)
        } else {
            (DiscoveryPacket::search_ps4(), DISCOVERY_PORT_PS4)
        };
        self.send_packet(&packet, SocketAddr::new(target_ip, port))
            .await
    }

    /// Sends a `WAKEUP` packet to `target_ip` on the standard PS4 (`987`) or PS5 (`9302`) port.
    pub async fn send_wakeup(
        &self,
        target_ip: IpAddr,
        user_credential: u64,
        ps5: bool,
    ) -> io::Result<usize> {
        let (packet, port) = if ps5 {
            (
                DiscoveryPacket::wakeup_ps5(user_credential),
                DISCOVERY_PORT_PS5,
            )
        } else {
            (
                DiscoveryPacket::wakeup_ps4(user_credential),
                DISCOVERY_PORT_PS4,
            )
        };
        self.send_packet(&packet, SocketAddr::new(target_ip, port))
            .await
    }

    /// Waits for a single UDP datagram and parses it as a discovery response.
    pub async fn recv_host(&self) -> io::Result<Result<DiscoveryHost, ProtoError>> {
        let mut buf = [0u8; RECV_BUF_SIZE];
        let (n, peer) = self.socket.recv_from(&mut buf).await?;
        let capped = n.min(RECV_BUF_SIZE - 1);
        Ok(parse_search_response(&buf[..capped], Some(peer.ip())))
    }

    /// Waits up to `timeout` for a single UDP datagram and parses it as a discovery response.
    ///
    /// Returns `Ok(None)` if the timeout expires before a packet arrives.
    pub async fn recv_host_timeout(
        &self,
        timeout: Duration,
    ) -> io::Result<Option<Result<DiscoveryHost, ProtoError>>> {
        match tokio::time::timeout(timeout, self.recv_host()).await {
            Ok(res) => res.map(Some),
            Err(_) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::HostState;

    #[tokio::test]
    async fn loopback_srch_and_response() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();

        let client = DiscoveryClient::bind_addr("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        client
            .send_packet(&DiscoveryPacket::search_ps5(), server_addr)
            .await
            .unwrap();

        let mut req_buf = [0u8; 256];
        let (n, client_addr) = server.recv_from(&mut req_buf).await.unwrap();
        assert_eq!(
            &req_buf[..n],
            b"SRCH * HTTP/1.1\ndevice-discovery-protocol-version:00030010\n\0"
        );

        let reply = b"HTTP/1.1 200 Ok\n\
            host-id:DEADBEEF0001\n\
            host-name:Loopback-PS5\n\
            host-type:PS5\n\
            host-request-port:997\n\
            device-discovery-protocol-version:00030010\n\
            system-version:09000001\n";
        server.send_to(reply, client_addr).await.unwrap();

        let received = client
            .recv_host_timeout(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(received.state, HostState::Ready);
        assert!(received.is_ps5());
        assert_eq!(received.host_id.as_deref(), Some("DEADBEEF0001"));
        assert_eq!(received.host_name.as_deref(), Some("Loopback-PS5"));
        assert_eq!(received.host_addr.as_deref(), Some("127.0.0.1"));
    }
}
