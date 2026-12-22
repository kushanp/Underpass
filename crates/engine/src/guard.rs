//! What one address may do (PLAN-safety.md S2, S4, S5).
//!
//! The limits are process-wide, set from Settings > Advanced
//! ([`underpass_core::tuning`]), and read on the engine thread and the
//! network threads alike, so they are atomics. Loopback is never limited:
//! it is this machine, and the tests run whole swarms on it.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use underpass_core::netaddr::{classify, AddrClass};
use underpass_core::tuning;

static CONNS_PER_IP: AtomicU32 = AtomicU32::new(tuning::CONNS_PER_IP.default as u32);
static INBOUND_PER_IP: AtomicU32 = AtomicU32::new(tuning::INBOUND_PER_IP.default as u32);
static ACCEPTS_PER_MINUTE: AtomicU32 = AtomicU32::new(tuning::ACCEPTS_PER_MINUTE.default as u32);
static LOCAL_PEERS: AtomicBool = AtomicBool::new(tuning::LOCAL_PEERS.default != 0);

/// Connections one address may hold to one torrent.
pub fn set_conns_per_ip(n: u64) {
    CONNS_PER_IP.store(tuning::CONNS_PER_IP.clamp(n) as u32, Ordering::Relaxed);
}

pub fn conns_per_ip() -> u32 {
    CONNS_PER_IP.load(Ordering::Relaxed)
}

/// Incoming connections one address may hold across every torrent.
pub fn set_inbound_per_ip(n: u64) {
    INBOUND_PER_IP.store(tuning::INBOUND_PER_IP.clamp(n) as u32, Ordering::Relaxed);
}

pub fn inbound_per_ip() -> u32 {
    INBOUND_PER_IP.load(Ordering::Relaxed)
}

/// Incoming connection attempts one address may make a minute.
pub fn set_accepts_per_minute(n: u64) {
    ACCEPTS_PER_MINUTE.store(tuning::ACCEPTS_PER_MINUTE.clamp(n) as u32, Ordering::Relaxed);
}

pub fn accepts_per_minute() -> u32 {
    ACCEPTS_PER_MINUTE.load(Ordering::Relaxed)
}

/// Whether local addresses named by others are dialled.
pub fn set_local_peers(on: bool) {
    LOCAL_PEERS.store(on, Ordering::Relaxed);
}

pub fn local_peers() -> bool {
    LOCAL_PEERS.load(Ordering::Relaxed)
}

/// Set by a test that runs its swarm on loopback and wants the limits.
static LIMIT_LOOPBACK: AtomicBool = AtomicBool::new(false);

/// Hold loopback to the per-address limits too, for tests only.
#[doc(hidden)]
pub fn set_limit_loopback(on: bool) {
    LIMIT_LOOPBACK.store(on, Ordering::Relaxed);
}

/// Whether the per-address limits apply to `ip`: everything but loopback.
pub fn limited(ip: IpAddr) -> bool {
    LIMIT_LOOPBACK.load(Ordering::Relaxed) || !ip.to_canonical().is_loopback()
}

/// Whether `addr` may be dialled. `trusted` is for an address from local
/// discovery, the user, or one this client kept: those may be local. One
/// from a tracker, the DHT or a peer may be local only when the user allows
/// it, and one that can never be a peer is refused from anyone.
pub fn dialable(addr: SocketAddr, trusted: bool) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match classify(addr.ip()) {
        AddrClass::Unroutable => false,
        AddrClass::Local => trusted || local_peers(),
        AddrClass::Public => true,
    }
}

/// The filters (a blocklist) every socket is checked against before any
/// work is done for it, on whichever thread it arrives.
static FILTERS: RwLock<Vec<Arc<dyn underpass_plugin::PeerFilter>>> = RwLock::new(Vec::new());

pub fn set_filters(filters: Vec<Arc<dyn underpass_plugin::PeerFilter>>) {
    *FILTERS.write().unwrap_or_else(|e| e.into_inner()) = filters;
}

/// Whether a filter refuses `addr`.
pub fn filtered(addr: SocketAddr) -> bool {
    FILTERS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|f| !f.accepts(addr))
}

/// Addresses whose attempts are counted at most; past it, the oldest are
/// forgotten, so spoofed sources cannot grow the map.
const MAX_TRACKED: usize = 4096;

/// A token bucket per address: a minute's allowance, refilled evenly.
struct Attempts {
    buckets: HashMap<IpAddr, (f64, Instant)>,
}

static ATTEMPTS: Mutex<Option<Attempts>> = Mutex::new(None);

/// Whether an incoming connection attempt from `from` (a TCP accept or a
/// µTP SYN) is taken. A filtered address is refused, and so is one past its
/// allowance a minute; the attempt costs it a token either way.
pub fn admit_attempt(from: SocketAddr) -> bool {
    if filtered(from) {
        return false;
    }
    if !limited(from.ip()) {
        return true;
    }
    admit_at(crate::reputation::ban_key(from.ip()), Instant::now(), accepts_per_minute())
}

fn admit_at(ip: IpAddr, now: Instant, per_minute: u32) -> bool {
    let mut guard = ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner());
    let attempts = guard.get_or_insert_with(|| Attempts { buckets: HashMap::new() });
    let capacity = f64::from(per_minute.max(1));
    if attempts.buckets.len() >= MAX_TRACKED && !attempts.buckets.contains_key(&ip) {
        // Forget the addresses that have been quiet longest: a full bucket
        // is what an unknown address starts with anyway.
        let mut ages: Vec<Instant> = attempts.buckets.values().map(|(_, t)| *t).collect();
        ages.sort_unstable();
        let cutoff = ages[ages.len() / 2];
        attempts.buckets.retain(|_, (_, t)| *t > cutoff);
    }
    let (tokens, last) = attempts.buckets.entry(ip).or_insert((capacity, now));
    let refill = now.saturating_duration_since(*last).as_secs_f64() * capacity / 60.0;
    *tokens = (*tokens + refill).min(capacity);
    *last = now;
    if *tokens >= 1.0 {
        *tokens -= 1.0;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sock(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn unroutable_addresses_are_never_dialled_and_local_ones_only_when_trusted() {
        assert!(!dialable(sock("224.0.0.1:6881"), true));
        assert!(!dialable(sock("1.2.3.4:0"), true));
        assert!(dialable(sock("1.2.3.4:6881"), false));
        assert!(dialable(sock("192.168.1.9:6881"), true));
        assert!(!dialable(sock("192.168.1.9:6881"), false) || local_peers());
        assert!(!dialable(sock("127.0.0.1:6881"), false) || local_peers());
    }

    #[test]
    fn attempts_past_the_allowance_wait_for_a_refill() {
        let ip: IpAddr = "203.0.114.7".parse().unwrap();
        let start = Instant::now();
        for _ in 0..5 {
            assert!(admit_at(ip, start, 5));
        }
        assert!(!admit_at(ip, start, 5), "the sixth in the same instant is refused");
        assert!(admit_at(ip, start + Duration::from_secs(12), 5), "one token back after a fifth of a minute");
        assert!(!admit_at(ip, start + Duration::from_secs(12), 5));
    }

    #[test]
    fn loopback_is_not_limited() {
        assert!(!limited("127.0.0.1".parse().unwrap()));
        assert!(!limited("::ffff:127.0.0.1".parse().unwrap()));
        assert!(limited("10.0.0.1".parse().unwrap()));
    }
}
