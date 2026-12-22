//! What kind of address a peer gave (PLAN-safety.md S4).
//!
//! A tracker, a DHT node or a peer's PEX can name any address. Some can never
//! be a peer (multicast, unspecified, reserved); dialling a local one
//! (loopback, private, link-local) on a stranger's word lets a swarm point
//! this client at services on its own network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The kind of an address, for deciding whether to dial it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrClass {
    /// Never a peer: unspecified, multicast, broadcast, reserved or a
    /// documentation range.
    Unroutable,
    /// This machine or its network: loopback, private, link-local, shared
    /// (CGNAT) or unique-local.
    Local,
    /// Anything else.
    Public,
}

/// The class of `ip`. An IPv4-mapped IPv6 address is its IPv4 address.
pub fn classify(ip: IpAddr) -> AddrClass {
    match ip.to_canonical() {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => classify_v6(v6),
    }
}

fn classify_v4(ip: Ipv4Addr) -> AddrClass {
    let [a, b, c, _] = ip.octets();
    let unroutable = ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || a == 0
        || a >= 240
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b & 0xfe) == 18);
    if unroutable {
        return AddrClass::Unroutable;
    }
    if ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (b & 0xc0) == 64) {
        return AddrClass::Local;
    }
    AddrClass::Public
}

fn classify_v6(ip: Ipv6Addr) -> AddrClass {
    let first = ip.segments()[0];
    if ip.is_unspecified() || ip.is_multicast() || (first == 0x2001 && ip.segments()[1] == 0x0db8) {
        return AddrClass::Unroutable;
    }
    if ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80 {
        return AddrClass::Local;
    }
    AddrClass::Public
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(s: &str) -> AddrClass {
        classify(s.parse().unwrap())
    }

    #[test]
    fn addresses_are_classified() {
        for s in ["0.0.0.0", "224.0.0.1", "255.255.255.255", "240.1.2.3", "0.1.2.3", "192.0.2.5", "::", "ff02::1", "2001:db8::1"] {
            assert_eq!(class(s), AddrClass::Unroutable, "{s}");
        }
        for s in ["127.0.0.1", "10.1.2.3", "172.16.0.9", "192.168.1.1", "169.254.3.4", "100.64.0.1", "::1", "fd00::5", "fe80::1", "::ffff:192.168.1.2"] {
            assert_eq!(class(s), AddrClass::Local, "{s}");
        }
        for s in ["1.2.3.4", "8.8.8.8", "100.128.0.1", "2a00:1450::1", "::ffff:8.8.4.4"] {
            assert_eq!(class(s), AddrClass::Public, "{s}");
        }
    }
}
