//! Choking: which peers we upload to (BEP 3, FR-15).
//!
//! The standard tit-for-tat scheme. Every [`RECHOKE_EVERY`] the
//! [`UPLOAD_SLOTS`] interested peers that serve us fastest are unchoked; while
//! seeding there is nothing to receive, so the ones that take data from us
//! fastest are kept instead. Every [`OPTIMISTIC_EVERY`] one more interested
//! peer, chosen at random, gets a slot, so a new peer has a chance to show
//! what it can do. Between rechokes a free slot is filled at once, so a quiet
//! swarm does not keep an interested peer waiting ten seconds.
//!
//! Without this every peer was unchoked the moment it connected and stayed
//! that way: no limit on how many we served, and no preference for the peers
//! that serve us.
//!
//! The module holds no connections: the engine hands it a snapshot of each
//! peer and applies the decisions, so the policy is testable on its own.
#![forbid(unsafe_code)]

type PeerId = u32;
pub use underpass_plugin::Candidate;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Regular upload slots, filled by rate.
pub const UPLOAD_SLOTS: usize = 4;
/// How often the regular slots are re-ranked.
pub const RECHOKE_EVERY: Duration = Duration::from_secs(10);
/// How often the optimistic slot moves to another peer.
pub const OPTIMISTIC_EVERY: Duration = Duration::from_secs(30);

/// The choke state that lasts between calls: the rechoke clocks and the
/// optimistic peer.
#[derive(Debug)]
pub struct Choker {
    next_rechoke: Option<Instant>,
    next_optimistic: Option<Instant>,
    optimistic: Option<PeerId>,
    rng: u64,
}

impl Default for Choker {
    fn default() -> Self {
        Self::new()
    }
}

impl Choker {
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self::with_seed(seed)
    }

    /// A choker with a fixed random seed, for tests.
    pub fn with_seed(seed: u64) -> Self {
        Self {
            next_rechoke: None,
            next_optimistic: None,
            optimistic: None,
            rng: seed | 1,
        }
    }

    /// The peer holding the optimistic slot, if any.
    pub fn optimistic(&self) -> Option<PeerId> {
        self.optimistic
    }

    fn next_random(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// Decide who is choked at `now`, returning `(peer, choke)` for each peer
    /// whose state changes.
    ///
    /// `seeding` ranks by our speed to each peer rather than its speed to us.
    pub fn decide(
        &mut self,
        now: Instant,
        peers: &[Candidate],
        seeding: bool,
    ) -> Vec<(PeerId, bool)> {
        // A peer that left gives up its optimistic slot.
        if self
            .optimistic
            .is_some_and(|o| !peers.iter().any(|c| c.peer == o && c.interested))
        {
            self.optimistic = None;
        }
        let rechoke = self.next_rechoke.is_none_or(|due| now >= due);
        let rotate = self.optimistic.is_none() || self.next_optimistic.is_none_or(|due| now >= due);

        let unchoke: HashSet<PeerId> = if rechoke {
            self.next_rechoke = Some(now + RECHOKE_EVERY);
            let regular = self.rank(peers, seeding);
            if rotate {
                self.rotate_optimistic(now, peers, &regular);
            }
            regular.into_iter().chain(self.optimistic).collect()
        } else {
            // Between rechokes, keep who is unchoked and fill free slots.
            // The optimistic slot only moves at a rechoke.
            let mut keep: HashSet<PeerId> = peers
                .iter()
                .filter(|c| !c.choked && c.interested)
                .map(|c| c.peer)
                .collect();
            let free = (UPLOAD_SLOTS + 1).saturating_sub(keep.len());
            let waiting: Vec<PeerId> = self
                .rank(peers, seeding)
                .into_iter()
                .chain(
                    peers
                        .iter()
                        .filter(|c| c.interested && c.choked)
                        .map(|c| c.peer),
                )
                .filter(|p| !keep.contains(p))
                .collect::<Vec<_>>();
            let mut seen = HashSet::new();
            keep.extend(waiting.into_iter().filter(|p| seen.insert(*p)).take(free));
            keep
        };

        peers
            .iter()
            .filter_map(|c| {
                let should_choke = !unchoke.contains(&c.peer);
                (should_choke != c.choked).then_some((c.peer, should_choke))
            })
            .collect()
    }

    /// The [`UPLOAD_SLOTS`] interested peers with the best rate, best first.
    /// Ties go to the lower peer id, so the choice is deterministic.
    fn rank(&self, peers: &[Candidate], seeding: bool) -> Vec<PeerId> {
        let mut interested: Vec<&Candidate> = peers.iter().filter(|c| c.interested).collect();
        let rate = |c: &Candidate| if seeding { c.up_rate } else { c.down_rate };
        interested.sort_by(|a, b| {
            rate(b)
                .partial_cmp(&rate(a))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.peer.cmp(&b.peer))
        });
        interested
            .into_iter()
            .take(UPLOAD_SLOTS)
            .map(|c| c.peer)
            .collect()
    }

    /// Move the optimistic slot to a random interested peer outside
    /// `regular`, or clear it when there is none.
    fn rotate_optimistic(&mut self, now: Instant, peers: &[Candidate], regular: &[PeerId]) {
        let pool: Vec<PeerId> = peers
            .iter()
            .filter(|c| c.interested && !regular.contains(&c.peer))
            .map(|c| c.peer)
            .collect();
        self.optimistic = if pool.is_empty() {
            None
        } else {
            Some(pool[(self.next_random() % pool.len() as u64) as usize])
        };
        self.next_optimistic = Some(now + OPTIMISTIC_EVERY);
    }
}

impl underpass_plugin::ChokePolicy for Choker {
    fn decide(&mut self, now: Instant, peers: &[Candidate], seeding: bool) -> Vec<(u32, bool)> {
        Choker::decide(self, now, peers, seeding)
    }
}

pub struct Builtin;
impl underpass_plugin::Plugin for Builtin {
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "tit-for-tat",
            name: "Tit for tat",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: true,
        }
    }
    fn init(
        &mut self,
        reg: &mut underpass_plugin::Registrar,
        _: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<()> {
        reg.choke_policy = Some(std::sync::Arc::new(|| Box::new(Choker::new()) as Box<dyn underpass_plugin::ChokePolicy>));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: PeerId, interested: bool, down: f64, up: f64) -> Candidate {
        Candidate {
            peer: id,
            interested,
            choked: true,
            down_rate: down,
            up_rate: up,
        }
    }

    /// Apply decisions to the snapshot, as the engine would.
    fn apply(changes: &[(PeerId, bool)], peers: &mut [Candidate]) {
        for (id, choke) in changes {
            if let Some(c) = peers.iter_mut().find(|c| c.peer == *id) {
                c.choked = *choke;
            }
        }
    }

    fn unchoked(peers: &[Candidate]) -> Vec<PeerId> {
        let mut v: Vec<PeerId> = peers.iter().filter(|c| !c.choked).map(|c| c.peer).collect();
        v.sort();
        v
    }

    #[test]
    fn the_fastest_four_plus_one_optimistic_are_unchoked() {
        // Ten interested peers, peer i sending to us at i KB/s.
        let mut peers: Vec<Candidate> = (0..10)
            .map(|i| peer(i, true, f64::from(i) * 1000.0, 0.0))
            .collect();
        let mut c = Choker::with_seed(7);
        let t = Instant::now();
        apply(&c.decide(t, &peers, false), &mut peers);
        let open = unchoked(&peers);
        assert_eq!(open.len(), UPLOAD_SLOTS + 1);
        for fast in 6..10 {
            assert!(open.contains(&fast), "peer {fast} is among the fastest");
        }
        let optimistic = c.optimistic().expect("an optimistic slot is given");
        assert!(
            optimistic < 6,
            "the optimistic peer is not one of the fastest"
        );
    }

    #[test]
    fn a_peer_that_does_not_want_data_gets_no_slot() {
        let mut peers = vec![peer(1, false, 9e6, 0.0), peer(2, true, 10.0, 0.0)];
        let mut c = Choker::with_seed(1);
        apply(&c.decide(Instant::now(), &peers, false), &mut peers);
        assert_eq!(unchoked(&peers), vec![2]);
    }

    #[test]
    fn seeding_ranks_by_what_peers_take_from_us() {
        let mut peers: Vec<Candidate> = (0..6)
            .map(|i| peer(i, true, f64::from(10 - i) * 1e6, f64::from(i) * 1000.0))
            .collect();
        let mut c = Choker::with_seed(3);
        apply(&c.decide(Instant::now(), &peers, true), &mut peers);
        let open = unchoked(&peers);
        for fast in 2..6 {
            assert!(open.contains(&fast), "peer {fast} takes the most from us");
        }
    }

    #[test]
    fn slots_are_re_ranked_only_every_ten_seconds() {
        let mut peers: Vec<Candidate> = (0..8)
            .map(|i| peer(i, true, f64::from(i) * 1000.0, 0.0))
            .collect();
        let mut c = Choker::with_seed(11);
        let t = Instant::now();
        apply(&c.decide(t, &peers, false), &mut peers);
        let before = unchoked(&peers);

        // Peer 0 becomes the fastest, but the slots hold until the rechoke.
        peers[0].down_rate = 1e9;
        let changes = c.decide(t + Duration::from_secs(5), &peers, false);
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(unchoked(&peers), before);

        apply(&c.decide(t + RECHOKE_EVERY, &peers, false), &mut peers);
        assert!(unchoked(&peers).contains(&0), "the rechoke picks it up");
    }

    #[test]
    fn the_optimistic_slot_rotates_every_thirty_seconds() {
        let mut peers: Vec<Candidate> = (0..20)
            .map(|i| peer(i, true, if i < 4 { 1e6 } else { 0.0 }, 0.0))
            .collect();
        let mut c = Choker::with_seed(5);
        let t = Instant::now();
        let mut seen = HashSet::new();
        for round in 0..12u32 {
            let now = t + OPTIMISTIC_EVERY * round;
            apply(&c.decide(now, &peers, false), &mut peers);
            let o = c.optimistic().expect("there is always a candidate");
            assert!(o >= 4, "the optimistic peer is outside the regular four");
            assert_eq!(unchoked(&peers).len(), UPLOAD_SLOTS + 1);
            seen.insert(o);
        }
        assert!(seen.len() > 3, "the slot moves around: {seen:?}");

        // Within one period it stays put.
        let o = c.optimistic();
        c.decide(
            t + OPTIMISTIC_EVERY * 11 + Duration::from_secs(10),
            &peers,
            false,
        );
        assert_eq!(c.optimistic(), o);
    }

    #[test]
    fn a_newly_interested_peer_does_not_wait_for_a_free_slot() {
        let mut peers = vec![peer(1, true, 0.0, 0.0), peer(2, false, 0.0, 0.0)];
        let mut c = Choker::with_seed(9);
        let t = Instant::now();
        apply(&c.decide(t, &peers, false), &mut peers);
        assert_eq!(unchoked(&peers), vec![1]);
        peers[1].interested = true;
        apply(
            &c.decide(t + Duration::from_secs(1), &peers, false),
            &mut peers,
        );
        assert_eq!(unchoked(&peers), vec![1, 2]);
    }

    #[test]
    fn a_full_house_makes_a_newcomer_wait_for_the_rechoke() {
        let mut peers: Vec<Candidate> = (0..5).map(|i| peer(i, true, 1000.0, 0.0)).collect();
        let mut c = Choker::with_seed(2);
        let t = Instant::now();
        apply(&c.decide(t, &peers, false), &mut peers);
        assert_eq!(unchoked(&peers).len(), 5);
        peers.push(peer(9, true, 5e6, 0.0));
        let changes = c.decide(t + Duration::from_secs(2), &peers, false);
        assert!(changes.is_empty(), "every slot is taken: {changes:?}");
        apply(&c.decide(t + RECHOKE_EVERY, &peers, false), &mut peers);
        assert!(
            unchoked(&peers).contains(&9),
            "the fast newcomer wins a slot"
        );
    }
}
