//! Node ids tied to addresses (BEP 42), and the routing table's limits on
//! what one address or network may hold (PLAN-safety.md S3).
//!
//! A node whose id is chosen freely can sit next to any info hash and
//! answer every lookup for it. BEP 42 derives the first 21 bits of an id
//! from the node's IP, so an attacker needs an address per id it wants.

use crate::NodeId;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use underpass_core::netaddr::{classify, AddrClass};

/// Whether the table holds one node per address, and one per /24 (/64)
/// network in a bucket ([`underpass_core::tuning::DHT_RESTRICT_IPS`]).
static RESTRICT_IPS: AtomicBool = AtomicBool::new(underpass_core::tuning::DHT_RESTRICT_IPS.default != 0);
/// Whether a node whose id does not match its address is left out of the
/// table, rather than only replaced first
/// ([`underpass_core::tuning::DHT_ENFORCE_NODE_ID`]).
static ENFORCE: AtomicBool = AtomicBool::new(underpass_core::tuning::DHT_ENFORCE_NODE_ID.default != 0);

pub fn set_restrict_ips(on: bool) {
    RESTRICT_IPS.store(on, Ordering::Relaxed);
}

pub fn restrict_ips() -> bool {
    RESTRICT_IPS.load(Ordering::Relaxed)
}

pub fn set_enforce_node_id(on: bool) {
    ENFORCE.store(on, Ordering::Relaxed);
}

pub fn enforce_node_id() -> bool {
    ENFORCE.load(Ordering::Relaxed)
}

/// CRC-32C (Castagnoli), the checksum BEP 42 uses.
const CRC32C: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0x82F6_3B78 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc = CRC32C[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// The checksum an id for `ip` with random byte `r` must start with.
fn prefix(ip: IpAddr, r: u8) -> u32 {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let mut b = v4.octets();
            for (byte, mask) in b.iter_mut().zip([0x03, 0x0f, 0x3f, 0xff]) {
                *byte &= mask;
            }
            b[0] |= (r & 7) << 5;
            crc32c(&b)
        }
        IpAddr::V6(v6) => {
            let mut b = [0u8; 8];
            b.copy_from_slice(&v6.octets()[..8]);
            for (byte, mask) in b.iter_mut().zip([0x01, 0x03, 0x07, 0x0f, 0x1f, 0x3f, 0x7f, 0xff]) {
                *byte &= mask;
            }
            b[0] |= (r & 7) << 5;
            crc32c(&b)
        }
    }
}

/// Whether BEP 42 leaves `ip` out: a local address has no public identity
/// to tie an id to.
pub fn exempt(ip: IpAddr) -> bool {
    classify(ip) != AddrClass::Public
}

/// Whether `id` is one a node at `ip` may hold (BEP 42). A local address
/// may hold any.
pub fn is_secure_id(id: &NodeId, ip: IpAddr) -> bool {
    if exempt(ip) {
        return true;
    }
    let crc = prefix(ip, id[19]);
    id[0] == (crc >> 24) as u8 && id[1] == (crc >> 16) as u8 && (id[2] & 0xf8) == ((crc >> 8) as u8 & 0xf8)
}

/// A secure id for `ip`, its free bits taken from `random`.
pub fn secure_id_for(ip: IpAddr, random: &NodeId) -> NodeId {
    let mut id = *random;
    let crc = prefix(ip, id[19]);
    id[0] = (crc >> 24) as u8;
    id[1] = (crc >> 16) as u8;
    id[2] = ((crc >> 8) as u8 & 0xf8) | (id[2] & 7);
    id
}

/// The network an address belongs to for the per-bucket limit: its /24,
/// or its /64 for IPv6.
pub fn network_of(ip: IpAddr) -> [u8; 8] {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            [4, o[0], o[1], o[2], 0, 0, 0, 0]
        }
        IpAddr::V6(v6) => {
            let mut n = [0u8; 8];
            n.copy_from_slice(&v6.octets()[..8]);
            n
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The examples in BEP 42.
    #[test]
    fn ids_match_the_bep_examples() {
        let cases = [
            ("124.31.75.21", 1u8, [0x5f, 0xbf, 0xbf]),
            ("21.75.31.124", 86, [0x5a, 0x3c, 0xe9]),
            ("65.23.51.170", 22, [0xa5, 0xd4, 0x32]),
            ("84.124.73.14", 65, [0x1b, 0x03, 0x21]),
            ("43.213.53.83", 90, [0xe5, 0x6f, 0x6c]),
        ];
        for (ip, r, start) in cases {
            let ip: IpAddr = ip.parse().unwrap();
            let mut random = [0u8; 20];
            random[19] = r;
            random[2] = start[2] & 7;
            let id = secure_id_for(ip, &random);
            assert_eq!(id[0], start[0], "{ip}");
            assert_eq!(id[1], start[1], "{ip}");
            assert_eq!(id[2] & 0xf8, start[2] & 0xf8, "{ip}");
            assert!(is_secure_id(&id, ip), "{ip}");
            let other: IpAddr = "8.8.8.8".parse().unwrap();
            assert!(!is_secure_id(&id, other) || prefix(other, r) >> 11 == prefix(ip, r) >> 11);
        }
    }

    #[test]
    fn local_addresses_may_hold_any_id() {
        assert!(is_secure_id(&[0xAB; 20], "192.168.1.5".parse().unwrap()));
        assert!(is_secure_id(&[0xAB; 20], "127.0.0.1".parse().unwrap()));
        assert!(!is_secure_id(&[0xAB; 20], "124.31.75.21".parse().unwrap()));
    }

    #[test]
    fn an_ipv6_id_checks_against_its_own_address() {
        let ip: IpAddr = "2a00:1450:4001:80b::200e".parse().unwrap();
        let id = secure_id_for(ip, &[7; 20]);
        assert!(is_secure_id(&id, ip));
        assert!(!is_secure_id(&[7; 20], ip) || id == [7; 20]);
    }

    #[test]
    fn networks_group_by_24_and_64() {
        assert_eq!(network_of("1.2.3.4".parse().unwrap()), network_of("1.2.3.200".parse().unwrap()));
        assert_ne!(network_of("1.2.3.4".parse().unwrap()), network_of("1.2.4.4".parse().unwrap()));
        assert_eq!(network_of("2001:470::1".parse().unwrap()), network_of("2001:470::ffff".parse().unwrap()));
    }
}
