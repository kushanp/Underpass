//! Finding the peers that send data failing its hash (PLAN-banning.md).
//!
//! The engine records who sent each block of a piece. When the piece fails
//! its hash, a piece with one sender proves that sender bad. A piece with
//! several is a *suspect*: each sender gets a strike, and the hashes of the
//! bad blocks are kept. When the piece later passes, each block's good hash
//! shows exactly who sent a bad one, and the senders whose blocks were all
//! good lose that strike ("smart ban"). Strikes past a threshold ban an
//! address anyway, for a piece that never passes or whose record was
//! dropped for space.
//!
//! Bans are by IP address, for one torrent, for the life of its session.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// How many failed pieces shared with other senders ban an address
/// ([`underpass_core::tuning::BAN_STRIKES`]).
static STRIKES: AtomicU32 = AtomicU32::new(underpass_core::tuning::BAN_STRIKES.default as u32);
/// Whether a bad sender is banned, or only counted and logged
/// ([`underpass_core::tuning::BAN_BAD_PEERS`]).
static ENABLED: AtomicBool = AtomicBool::new(underpass_core::tuning::BAN_BAD_PEERS.default != 0);

/// Misbehaviour (protocol violations, request floods, requests never
/// answered) that bans an address; 0 never bans for it
/// ([`underpass_core::tuning::BAN_VIOLATIONS`]).
static VIOLATIONS: AtomicU32 = AtomicU32::new(underpass_core::tuning::BAN_VIOLATIONS.default as u32);
/// The IPv6 prefix a ban and a strike cover
/// ([`underpass_core::tuning::BAN_IPV6_PREFIX`]).
static IPV6_PREFIX: AtomicU32 = AtomicU32::new(underpass_core::tuning::BAN_IPV6_PREFIX.default as u32);

pub fn set_violations(n: u64) {
    VIOLATIONS.store(underpass_core::tuning::BAN_VIOLATIONS.clamp(n) as u32, Ordering::Relaxed);
}

pub fn violations() -> u32 {
    VIOLATIONS.load(Ordering::Relaxed)
}

pub fn set_ipv6_prefix(bits: u64) {
    IPV6_PREFIX.store(underpass_core::tuning::BAN_IPV6_PREFIX.clamp(bits) as u32, Ordering::Relaxed);
}

pub fn ipv6_prefix() -> u32 {
    IPV6_PREFIX.load(Ordering::Relaxed)
}

/// Set the strikes that ban an address, held to the tunable's bounds.
pub fn set_strikes(n: u64) {
    STRIKES.store(underpass_core::tuning::BAN_STRIKES.clamp(n) as u32, Ordering::Relaxed);
}

pub fn strikes() -> u32 {
    STRIKES.load(Ordering::Relaxed)
}

/// Ban bad senders (true), or only count and log them (false).
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Addresses whose misbehaviour is counted at most per torrent; past it
/// the count starts over, so a flood of addresses cannot grow it.
const MAX_TRACKED: usize = 1024;

/// The most failed pieces whose block hashes are kept per torrent. The
/// oldest goes first; its strikes stay.
pub const MAX_SUSPECTS: usize = 64;

/// The address bans and strikes are kept by: an IPv4-mapped IPv6 address is
/// the IPv4 peer it stands for, and an IPv6 address is its network, as long
/// as [`ipv6_prefix`] says: one host is usually given a whole /64.
pub fn ban_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let bits = ipv6_prefix().min(128);
                let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
                IpAddr::V6(std::net::Ipv6Addr::from(u128::from(v6) & mask))
            }
        },
        v4 => v4,
    }
}

/// Why an address was banned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanReason {
    /// It sent every block of a piece that failed.
    SoleSender,
    /// It sent a block that differed from the copy that passed.
    Proved,
    /// It shared too many failed pieces.
    Strikes,
    /// It broke the protocol, flooded us with requests or never answered
    /// them, too many times (PLAN-safety.md S6).
    Misbehaved,
}

impl BanReason {
    pub fn as_str(self) -> &'static str {
        match self {
            BanReason::SoleSender => "it sent all of a piece that failed its hash",
            BanReason::Proved => "its block differed from the copy that passed",
            BanReason::Strikes => "it shared too many pieces that failed their hash",
            BanReason::Misbehaved => "it broke the protocol or stalled too many times",
        }
    }
}

/// One failed piece with several senders: who sent each block, and the
/// hash of what they sent.
struct Suspect {
    piece: u32,
    blocks: Vec<(Option<IpAddr>, [u8; 20])>,
}

/// One torrent's record of who sent bad data.
#[derive(Default)]
pub struct Reputation {
    strikes: HashMap<IpAddr, u32>,
    /// Misbehaviour per address, capped at [`MAX_TRACKED`] addresses.
    misbehaved: HashMap<IpAddr, u32>,
    banned: HashSet<IpAddr>,
    new_bans: Vec<(IpAddr, BanReason)>,
    suspects: VecDeque<Suspect>,
}

impl Reputation {
    /// Whether a failed copy of `piece` is waiting for a good one, so its
    /// block hashes are wanted when it passes.
    pub fn is_suspect(&self, piece: u32) -> bool {
        self.suspects.iter().any(|s| s.piece == piece)
    }

    pub fn is_banned(&self, ip: IpAddr) -> bool {
        self.banned.contains(&ban_key(ip))
    }

    /// How many addresses are banned.
    pub fn banned_count(&self) -> usize {
        self.banned.len()
    }

    /// The strikes `ip` has.
    pub fn strikes_of(&self, ip: IpAddr) -> u32 {
        self.strikes.get(&ban_key(ip)).copied().unwrap_or(0)
    }

    /// Bans decided since the last call.
    pub fn take_bans(&mut self) -> Vec<(IpAddr, BanReason)> {
        std::mem::take(&mut self.new_bans)
    }

    /// `piece` failed its hash. `senders` names who sent each block, `None`
    /// where nobody is known (a block fed in by a test, or by a peer whose
    /// address was never given). `hashes` is each block's SHA-1, when the
    /// disk worker was asked for them.
    pub fn on_rejected(&mut self, piece: u32, senders: &[Option<IpAddr>], hashes: Option<Vec<[u8; 20]>>) {
        let distinct: HashSet<IpAddr> = senders.iter().flatten().map(|ip| ban_key(*ip)).collect();
        if distinct.is_empty() {
            return;
        }
        if distinct.len() == 1 && senders.iter().all(Option::is_some) {
            let ip = *distinct.iter().next().expect("one sender");
            self.ban(ip, BanReason::SoleSender);
            return;
        }
        let threshold = strikes();
        for ip in &distinct {
            let n = self.strikes.entry(*ip).or_insert(0);
            *n += 1;
            if *n >= threshold {
                self.ban(*ip, BanReason::Strikes);
            }
        }
        if let Some(hashes) = hashes.filter(|h| h.len() == senders.len()) {
            if self.suspects.len() >= MAX_SUSPECTS {
                self.suspects.pop_front();
            }
            let blocks = senders.iter().map(|s| s.map(ban_key)).zip(hashes).collect();
            self.suspects.push_back(Suspect { piece, blocks });
        }
    }

    /// `piece` passed. With `good` (each block's SHA-1), every failed copy of
    /// it on record is compared block by block: a sender of a block that
    /// differs is banned, and a sender whose blocks all matched loses that
    /// copy's strike.
    pub fn on_verified(&mut self, piece: u32, good: Option<&[[u8; 20]]>) {
        let Some(good) = good else {
            return;
        };
        let mut records = Vec::new();
        let mut rest = VecDeque::new();
        for suspect in std::mem::take(&mut self.suspects) {
            if suspect.piece == piece {
                records.push(suspect);
            } else {
                rest.push_back(suspect);
            }
        }
        self.suspects = rest;
        for record in records {
            if record.blocks.len() != good.len() {
                continue;
            }
            let mut bad = HashSet::new();
            let mut senders = HashSet::new();
            for ((sender, hash), good) in record.blocks.iter().zip(good) {
                if let Some(ip) = sender {
                    senders.insert(*ip);
                    if hash != good {
                        bad.insert(*ip);
                    }
                }
            }
            for ip in &bad {
                self.ban(*ip, BanReason::Proved);
            }
            for ip in senders.difference(&bad) {
                if let Some(n) = self.strikes.get_mut(ip) {
                    *n = n.saturating_sub(1);
                }
            }
        }
    }

    /// `ip` misbehaved: its connection broke the protocol, flooded us with
    /// requests, or never answered ours. Returns whether that banned it.
    pub fn on_misbehaved(&mut self, ip: IpAddr) -> bool {
        let limit = violations();
        let ip = ban_key(ip);
        if limit == 0 || self.banned.contains(&ip) {
            return false;
        }
        if self.misbehaved.len() >= MAX_TRACKED && !self.misbehaved.contains_key(&ip) {
            self.misbehaved.clear();
        }
        let n = self.misbehaved.entry(ip).or_insert(0);
        *n += 1;
        if *n < limit {
            return false;
        }
        self.misbehaved.remove(&ip);
        self.ban(ip, BanReason::Misbehaved);
        self.banned.contains(&ip)
    }

    fn ban(&mut self, ip: IpAddr, reason: BanReason) {
        if self.banned.contains(&ip) {
            return;
        }
        // The bad-data switch is for torrents whose data disagrees with its
        // hashes; misbehaviour has its own (a limit of 0).
        if !enabled() && reason != BanReason::Misbehaved {
            underpass_log::warn!("a peer would be banned ({}), but banning is off", reason.as_str());
            return;
        }
        self.banned.insert(ip);
        self.strikes.remove(&ip);
        self.new_bans.push((ip, reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u8) -> Option<IpAddr> {
        Some(IpAddr::from([10, 0, 0, n]))
    }

    #[test]
    fn a_sole_sender_is_banned_at_once() {
        let mut r = Reputation::default();
        r.on_rejected(3, &[ip(1), ip(1), ip(1)], None);
        assert_eq!(r.take_bans(), vec![(ip(1).unwrap(), BanReason::SoleSender)]);
        assert!(r.is_banned(ip(1).unwrap()));
        assert!(!r.is_suspect(3));
        // An unknown sender for one block makes it shared, not proved.
        let mut r = Reputation::default();
        r.on_rejected(3, &[ip(1), None], None);
        assert!(r.take_bans().is_empty());
        assert_eq!(r.strikes_of(ip(1).unwrap()), 1);
        // Nobody known: nobody blamed.
        let mut r = Reputation::default();
        r.on_rejected(3, &[None, None], None);
        assert_eq!(r.strikes_of(ip(1).unwrap()), 0);
    }

    #[test]
    fn a_passing_copy_proves_who_sent_the_bad_block() {
        let mut r = Reputation::default();
        let good = [[1u8; 20], [2; 20], [3; 20]];
        // 10.0.0.2 sent the middle block wrong.
        r.on_rejected(7, &[ip(1), ip(2), ip(1)], Some(vec![[1; 20], [9; 20], [3; 20]]));
        assert!(r.is_suspect(7));
        assert!(r.take_bans().is_empty(), "shared: strikes only");
        r.on_verified(7, Some(&good));
        assert_eq!(r.take_bans(), vec![(ip(2).unwrap(), BanReason::Proved)]);
        assert_eq!(r.strikes_of(ip(1).unwrap()), 0, "the honest sender's strike is cleared");
        assert!(!r.is_banned(ip(1).unwrap()));
        assert!(!r.is_suspect(7));
    }

    #[test]
    fn strikes_ban_and_the_record_is_capped() {
        let mut r = Reputation::default();
        for piece in 0..strikes() {
            r.on_rejected(piece, &[ip(1), ip(2)], None);
        }
        let mut bans = r.take_bans();
        bans.sort_by_key(|(ip, _)| *ip);
        assert_eq!(bans, vec![(ip(1).unwrap(), BanReason::Strikes), (ip(2).unwrap(), BanReason::Strikes)]);

        let mut r = Reputation::default();
        for piece in 0..MAX_SUSPECTS as u32 + 1 {
            r.on_rejected(piece, &[ip(3), ip(4)], Some(vec![[0; 20], [0; 20]]));
            r.on_verified(piece, None);
        }
        assert!(!r.is_suspect(0), "the oldest record went");
        assert!(r.is_suspect(MAX_SUSPECTS as u32));
    }

    #[test]
    fn a_mapped_address_is_its_ipv4_peer() {
        let v4 = IpAddr::from([192, 0, 2, 1]);
        let mapped = IpAddr::from(std::net::Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());
        let mut r = Reputation::default();
        r.on_rejected(0, &[Some(mapped), Some(mapped)], None);
        assert!(r.is_banned(v4));
    }
    #[test]
    fn misbehaviour_bans_at_the_limit() {
        let mut r = Reputation::default();
        let peer = ip(5).unwrap();
        for _ in 1..violations() {
            assert!(!r.on_misbehaved(peer));
        }
        assert!(r.on_misbehaved(peer));
        assert_eq!(r.take_bans(), vec![(peer, BanReason::Misbehaved)]);
        assert!(r.is_banned(peer));
    }

    #[test]
    fn an_ipv6_ban_covers_its_network() {
        let a: IpAddr = "2001:470:1:2::10".parse().unwrap();
        let b: IpAddr = "2001:470:1:2:ffff::1".parse().unwrap();
        let other: IpAddr = "2001:470:1:3::10".parse().unwrap();
        assert_eq!(ban_key(a), ban_key(b), "the default /64");
        assert_ne!(ban_key(a), ban_key(other));
        let mut r = Reputation::default();
        r.on_rejected(0, &[Some(a), Some(a)], None);
        assert!(r.is_banned(b));
        assert!(!r.is_banned(other));
    }
}
