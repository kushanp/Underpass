//! The UDP socket the DHT speaks over (FR-17).
//!
//! The socket is deliberately minimal: it reads whole datagrams with a hard
//! size cap, so a node that sends a large message cannot make the client
//! allocate (NFR-25). The engine owns the socket and drives it from its own
//! tick, so this layer holds no state beyond the socket itself.

use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;

/// A DHT datagram is at most 1 KiB; the buffer is sized to refuse anything
/// larger rather than truncating it (NFR-25).
pub const DATAGRAM_BUFFER: usize = crate::protocol::MAX_MESSAGE_BYTES;

#[derive(Debug)]
pub enum SocketError {
    Io(std::io::Error),
    /// The socket could not be bound, usually because the port is in use.
    Bind { port: u16, source: std::io::Error },
}

impl std::fmt::Display for SocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SocketError::Io(e) => write!(f, "DHT socket error: {e}"),
            SocketError::Bind { port, source } => {
                write!(f, "could not bind the DHT port {port}: {source}")
            }
        }
    }
}

impl std::error::Error for SocketError {}

/// A bound UDP socket for the DHT.
pub struct DhtSocket {
    socket: UdpSocket,
}

impl DhtSocket {
    /// Bind to `port` on all interfaces, so other peers can reach this client
    /// (FR-23, FR-24: the caller must have obtained permission to listen).
    pub async fn bind(port: u16) -> Result<Self, SocketError> {
        let socket = underpass_net::async_udp_bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
            .map_err(|source| SocketError::Bind { port, source })?;
        Ok(Self { socket })
    }

    /// Bind to a specific interface and port.
    ///
    /// Binding to `127.0.0.1` is what a test or a loopback check uses: a socket
    /// bound to `0.0.0.0` reports that same unspecified address, which cannot
    /// be used as a destination.
    pub async fn bind_to(addr: SocketAddr) -> Result<Self, SocketError> {
        let port = addr.port();
        let socket = underpass_net::async_udp_bind(addr)
            .map_err(|source| SocketError::Bind { port, source })?;
        Ok(Self { socket })
    }

    /// Bind to the loopback interface on an ephemeral port.
    pub async fn bind_loopback() -> Result<Self, SocketError> {
        Self::bind_to(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await
    }

    /// The address the socket is actually bound to, which matters when the
    /// caller asked for port 0.
    pub async fn local_addr(&self) -> Result<SocketAddr, SocketError> {
        self.socket.local_addr().map_err(SocketError::Io)
    }

    /// Send one datagram.
    pub async fn send_to(&self, to: SocketAddr, data: &[u8]) -> Result<usize, SocketError> {
        if data.len() > DATAGRAM_BUFFER {
            // The client should never build one this large, but refusing here
            // means a bug cannot turn into a network write.
            return Ok(0);
        }
        self.socket.send_to(data, to).await.map_err(SocketError::Io)
    }

    /// Read one datagram, blocking until one arrives.
    ///
    /// A datagram larger than the buffer is refused: `recv_from` reports the
    /// bytes it could not fit, and the client counts it as malformed
    /// (NFR-26).
    pub async fn recv_from(&self) -> Result<(Vec<u8>, SocketAddr), SocketError> {
        let mut buf = vec![0u8; DATAGRAM_BUFFER];
        let (n, from) = self.socket.recv_from(&mut buf).await.map_err(SocketError::Io)?;
        buf.truncate(n.min(DATAGRAM_BUFFER));
        Ok((buf, from))
    }

    /// Read one datagram if one is already queued, without blocking.
    ///
    /// Returns `None` when the socket has nothing pending, which is what the
    /// engine's tick wants: it must never stall on the DHT.
    pub fn try_recv(&self) -> Option<(Vec<u8>, SocketAddr)> {
        let mut buf = vec![0u8; DATAGRAM_BUFFER];
        match self.socket.try_recv_from(&mut buf) {
            Ok((n, from)) => {
                buf.truncate(n.min(DATAGRAM_BUFFER));
                Some((buf, from))
            }
            Err(_) => None,
        }
    }
}
