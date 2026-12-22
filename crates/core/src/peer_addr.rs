//! Peer endpoint addressing, shared by the tracker, DHT, PEX, and LSD layers
//! (FR-25, FR-26).

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;

/// Where a peer address was learned (FR-25, §5.1 `peer.source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PeerSource {
    Tracker,
    Dht,
    Pex,
    Lsd,
}

impl PeerSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PeerSource::Tracker => "tracker",
            PeerSource::Dht => "dht",
            PeerSource::Pex => "pex",
            PeerSource::Lsd => "lsd",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "tracker" => PeerSource::Tracker,
            "dht" => PeerSource::Dht,
            "pex" => PeerSource::Pex,
            "lsd" => PeerSource::Lsd,
            _ => return None,
        })
    }
}

/// A peer endpoint: an address plus a port, in a fixed 18-byte layout so a
/// large peer table stays compact (§5.1, NFR-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerAddr {
    /// Socket address as an IPv4-mapped IPv6 value, so v4 and v6 share one
    /// field. v4 peers occupy the low 4 bytes.
    ip: [u8; 16],
    port: u16,
}

impl PeerAddr {
    pub fn from_socket(addr: SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(v4) => {
                let mut ip = [0u8; 16];
                ip[10] = 0xff;
                ip[11] = 0xff;
                ip[12..16].copy_from_slice(&v4.ip().octets());
                Self { ip, port: v4.port() }
            }
            SocketAddr::V6(v6) => Self {
                ip: v6.ip().octets(),
                port: v6.port(),
            },
        }
    }

    pub fn to_socket(self) -> SocketAddr {
        let octets = Ipv6Addr::from(self.ip);
        // A v4-mapped address is presented back as v4 so the OS picks IPv4.
        if let Some(v4) = octets.to_ipv4_mapped() {
            SocketAddr::from((v4, self.port))
        } else {
            SocketAddr::from((octets, self.port))
        }
    }

    pub fn new(ip: Ipv4Addr, port: u16) -> Self {
        Self::from_socket(SocketAddr::from((ip, port)))
    }

    pub fn port(self) -> u16 {
        self.port
    }

    pub fn is_ipv4(self) -> bool {
        Ipv6Addr::from(self.ip).to_ipv4_mapped().is_some()
    }

    pub fn ip_bytes(self) -> [u8; 16] {
        self.ip
    }

    /// "ip:port", the form the store persists.
    pub fn to_storage(self) -> String {
        self.to_socket().to_string()
    }

    pub fn from_storage(s: &str) -> Option<Self> {
        // A bare IP with no port is not a usable peer endpoint.
        SocketAddr::from_str(s).ok().map(Self::from_socket)
    }
}

impl std::fmt::Display for PeerAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_socket())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_ipv4() {
        let a = PeerAddr::new(Ipv4Addr::new(192, 168, 1, 5), 6881);
        assert!(a.is_ipv4());
        assert_eq!(a.to_socket(), "192.168.1.5:6881".parse().unwrap());
    }

    #[test]
    fn round_trips_ipv6() {
        let a = PeerAddr::from_socket("[2001:db8::1]:6881".parse().unwrap());
        assert!(!a.is_ipv4());
        assert_eq!(a.to_socket(), "[2001:db8::1]:6881".parse().unwrap());
    }

    #[test]
    fn storage_round_trip() {
        for text in ["1.2.3.4:80", "[fe80::1]:51413"] {
            let a = PeerAddr::from_storage(text).unwrap();
            assert_eq!(PeerAddr::from_storage(&a.to_storage()), Some(a));
        }
    }

    #[test]
    fn rejects_address_without_port() {
        assert!(PeerAddr::from_storage("1.2.3.4").is_none());
        assert!(PeerAddr::from_storage("not an address").is_none());
    }

    #[test]
    fn v4_and_v4_mapped_compare_equal() {
        let v4 = PeerAddr::new(Ipv4Addr::new(10, 0, 0, 1), 100);
        let mapped = PeerAddr::from_socket("[::ffff:10.0.0.1]:100".parse().unwrap());
        assert_eq!(v4, mapped);
    }

    #[test]
    fn source_names_round_trip() {
        for s in [
            PeerSource::Tracker,
            PeerSource::Dht,
            PeerSource::Pex,
            PeerSource::Lsd,
        ] {
            assert_eq!(PeerSource::parse(s.as_str()), Some(s));
        }
    }
}

