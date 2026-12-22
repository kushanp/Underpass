//! The DHT client: bootstrap, peer lookup, and announce (FR-17).
//!
//! The client owns a bounded routing table, a token cache, and a set of
//! in-flight queries. It is deliberately single-threaded and non-blocking:
//! every network operation is a method the engine calls from its own tick, so
//! the discovery subsystem cannot add a thread (NFR-13).

use crate::protocol::{
    self, CompactInfo, Message, NodeId, PendingQuery, QueryKind, QueryType, TokenValue,
};
use crate::routing::{Bootstrap, Contact, RoutingTable, MAX_TOKENS};
use underpass_core::PeerAddr;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// How long a query may go unanswered before it is given up (BEP 5 nodes
/// answer in well under a second; the slack covers a slow link).
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Peers kept per lookup. The engine drains what it needs; the rest is only
/// for de-duplication, so it is capped (NFR-8).
const MAX_LOOKUP_PEERS: usize = 500;

/// A DHT token and the node that issued it (FR-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token {
    node: NodeId,
    value: TokenValue,
}

/// Peers discovered for one info hash.
#[derive(Debug, Clone, Default)]
pub struct Lookup {
    /// Peers found so far, deduplicated.
    pub peers: Vec<PeerAddr>,
    /// True once the query has stopped and can be dropped.
    pub complete: bool,
    /// The number of round trips so far, which bounds the search.
    pub rounds: u8,
}

/// Counters for the log and the support bundle (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DhtCounters {
    pub queries_sent: u64,
    pub responses_received: u64,
    pub errors_received: u64,
    /// Messages that could not be decoded or were oversized (NFR-26).
    pub malformed_dropped: u64,
    /// Responses and errors that matched no query in flight to their
    /// sender, and were dropped.
    pub unmatched_dropped: u64,
    pub nodes_discovered: u64,
    pub peers_discovered: u64,
    pub announces_sent: u64,
}

/// How the client should be driven. The engine owns the socket; this returns
/// the datagrams to send and consumes the ones that arrive.
#[derive(Debug, Default)]
pub struct Outbox {
    /// Datagrams to write to the UDP socket.
    pub to_send: Vec<(SocketAddr, Vec<u8>)>,
    /// The transactions whose deadline has passed and which should be retried
    /// or dropped.
    pub expired: Vec<NodeId>,
}

pub struct Dht {
    table: RoutingTable,
    bootstrap: Bootstrap,
    self_id: NodeId,
    /// Peers learned per info hash.
    lookups: HashMap<NodeId, Lookup>,
    /// Queries in flight, keyed by transaction id, with the address each
    /// went to: an answer counts only from there.
    pending: HashMap<[u8; 2], (SocketAddr, PendingQuery)>,
    /// When each pending query went out. A node that never answers would
    /// otherwise hold its entry forever: the map grew without bound, and a
    /// lookup with any unanswered query was never re-issued (NFR-8).
    sent_at: HashMap<[u8; 2], std::time::Instant>,
    /// Nodes already asked for each running lookup, so each round asks nodes
    /// it has not asked yet and the search actually moves (BEP 5).
    queried: HashMap<NodeId, HashSet<SocketAddr>>,
    /// Tokens per info hash, capped (NFR-8).
    tokens: Vec<(NodeId, Vec<Token>)>,
    counters: DhtCounters,
    /// Whether the routing table has been seeded at all.
    bootstrapped: bool,
    /// A monotonically increasing clock for contact liveness.
    clock: u64,
    /// Datagrams waiting to be written, drained by `tick`.
    pending_outbox: Vec<(SocketAddr, Vec<u8>)>,
    /// The last transaction id issued.
    last_transaction: [u8; 2],
    /// Our address as nodes report it (BEP 42), with the networks that said
    /// so: enough agreeing networks move our id to one that matches it.
    votes: HashMap<std::net::IpAddr, HashSet<[u8; 8]>>,
    /// Set when the id changed, until the owner takes it to save.
    id_changed: bool,
}

impl Default for Dht {
    fn default() -> Self {
        Self::new()
    }
}

impl Dht {
    /// Create a client with a new random node id.
    pub fn new() -> Self {
        Self::with_id(crate::routing::random_node_id())
    }

    /// Create a client with the node id `self_id`, which the caller keeps
    /// from one run to the next (BEP 5: a node keeps its id).
    pub fn with_id(self_id: NodeId) -> Self {
        Self {
            table: RoutingTable::new(self_id),
            bootstrap: Bootstrap::new(),
            self_id,
            lookups: HashMap::new(),
            pending: HashMap::new(),
            sent_at: HashMap::new(),
            queried: HashMap::new(),
            tokens: Vec::new(),
            counters: DhtCounters::default(),
            bootstrapped: false,
            clock: 0,
            pending_outbox: Vec::new(),
            last_transaction: [0, 0],
            votes: HashMap::new(),
            id_changed: false,
        }
    }

    pub fn self_id(&self) -> &NodeId {
        &self.self_id
    }

    pub fn table(&self) -> &RoutingTable {
        &self.table
    }

    pub fn counters(&self) -> DhtCounters {
        self.counters
    }

    /// The most recent transaction id, so a caller (or a test) can match a
    /// response to the query that produced it.
    pub fn last_transaction_sent(&self) -> [u8; 2] {
        self.last_transaction
    }

    /// Seed the routing table with a node, for bootstrapping from a configured
    /// list rather than the public one.
    pub fn bootstrap_add(&mut self, id: NodeId, addr: PeerAddr) {
        self.clock += 1;
        self.bootstrap.add(id, addr, self.clock);
        // The node goes into the routing table as well, so a lookup issued
        // before the bootstrap walk can still contact it.
        self.table.insert(Contact::new(id, addr, self.clock));
    }

    pub fn is_bootstrapped(&self) -> bool {
        self.bootstrapped
    }

    /// How many lookups are in flight, for the status bar.
    pub fn active_lookups(&self) -> usize {
        self.lookups.values().filter(|l| !l.complete).count()
    }

    /// Seed the routing table from the nodes added with [`Dht::bootstrap_add`]
    /// and issue the first `get_nodes` queries (FR-17).
    ///
    /// The public bootstrap host names are resolved by the caller at startup,
    /// never here, so this method performs no name resolution and cannot stall
    /// the engine's tick (NFR-13).
    pub fn bootstrap(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        self.clock += 1;
        for contact in self.bootstrap.nodes() {
            self.table.insert(*contact);
        }
        // `find_node` for our own id is the bootstrap query (BEP 5): it asks
        // for the nodes closest to us. `get_nodes` is not a BEP 5 method, and
        // every real node answered it with error 204, so the table never filled.
        let seeds: Vec<Contact> = self.bootstrap.nodes().to_vec();
        let mut out = Vec::new();
        for c in seeds {
            let txn = self.next_transaction();
            let msg = protocol::encode_query(
                txn,
                QueryType::FindNode,
                &self.self_id,
                Some(&self.self_id),
                None,
                None,
            );
            self.track(
                txn,
                c.addr.to_socket(),
                PendingQuery {
                    target: self.self_id,
                    transaction: txn,
                    kind: QueryKind::GetNodes,
                },
            );
            self.counters.queries_sent += 1;
            out.push((c.addr.to_socket(), msg));
        }
        self.bootstrapped = !out.is_empty();
        out
    }

    /// Look for peers sharing `info_hash` (FR-17).
    ///
    /// The query walks the k-closest nodes repeatedly, so it is issued on each
    /// call until the lookup completes.
    ///
    /// Returns true when a round went out. A round waits until the previous
    /// one has been answered or has timed out, so the nodes those answers
    /// added to the table are what the next round asks.
    pub fn get_peers(&mut self, info_hash: &NodeId, outbox: &mut Outbox) -> bool {
        self.lookups
            .entry(*info_hash)
            .or_default()
            .complete = false;
        let already = self
            .pending
            .values()
            .any(|(_, q)| q.target == *info_hash && q.kind == QueryKind::GetPeers);
        if already {
            return false;
        }
        // Contact the closest nodes to the target that this lookup has not
        // asked yet. Asking the same eight every round was a lookup that never
        // left its first neighbourhood.
        let asked = self.queried.entry(*info_hash).or_default();
        let closest: Vec<Contact> = self
            .table
            .closest(info_hash, QUERY_FANOUT * 8)
            .into_iter()
            .filter(|c| !asked.contains(&c.addr.to_socket()))
            .take(QUERY_FANOUT)
            .collect();
        for c in &closest {
            asked.insert(c.addr.to_socket());
        }
        let sent = !closest.is_empty();
        for c in closest {
            let txn = self.next_transaction();
            let msg = protocol::encode_query(
                txn,
                QueryType::GetPeers,
                &self.self_id,
                Some(info_hash),
                None,
                None,
            );
            self.track(
                txn,
                c.addr.to_socket(),
                PendingQuery {
                    target: *info_hash,
                    transaction: txn,
                    kind: QueryKind::GetPeers,
                },
            );
            self.counters.queries_sent += 1;
            outbox.to_send.push((c.addr.to_socket(), msg));
        }
        sent
    }

    /// Record a query as in flight, with the time it went out.
    fn track(&mut self, txn: [u8; 2], to: SocketAddr, query: PendingQuery) {
        self.pending.insert(txn, (to, query));
        self.sent_at.insert(txn, Instant::now());
    }

    /// Give up on queries nobody answered within [`QUERY_TIMEOUT`].
    fn expire_pending(&mut self) {
        self.expire_pending_at(Instant::now());
    }

    fn expire_pending_at(&mut self, now: Instant) {
        let sent_at = &mut self.sent_at;
        self.pending.retain(|txn, _| {
            sent_at
                .get(txn)
                .is_some_and(|t| now.saturating_duration_since(*t) < QUERY_TIMEOUT)
        });
        let pending = &self.pending;
        sent_at.retain(|txn, _| pending.contains_key(txn));
    }

    /// Announce this client's port for `info_hash` to the nodes that issued a
    /// token (FR-17).
    pub fn announce_peer(&mut self, info_hash: &NodeId, port: u16, outbox: &mut Outbox) {
        let tokens: Vec<Token> = self
            .tokens
            .iter()
            .find(|(h, _)| h == info_hash)
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        for token in tokens.iter().take(ANNOUNCE_FANOUT) {
            // The token is only usable at the node that issued it.
            let Some(contact) = self.find_contact(&token.node) else {
                continue;
            };
            let txn = self.next_transaction();
            // The token goes back exactly as the node issued it (BEP 5).
            // Sending its hex form meant every announce was rejected.
            let msg = protocol::encode_query(
                txn,
                QueryType::AnnouncePeer,
                &self.self_id,
                Some(info_hash),
                Some(port),
                Some(token.value.as_bytes()),
            );
            self.track(
                txn,
                contact,
                PendingQuery {
                    target: *info_hash,
                    transaction: txn,
                    kind: QueryKind::Announce { port },
                },
            );
            self.counters.queries_sent += 1;
            self.counters.announces_sent += 1;
            outbox.to_send.push((contact, msg));
        }
    }

    /// Handle a datagram from a node (FR-17, NFR-26).
    ///
    /// Returns any peers found, so the engine can connect to them.
    pub fn on_datagram(&mut self, from: SocketAddr, data: &[u8]) -> Vec<PeerAddr> {
        self.on_datagram_for(from, data)
            .into_iter()
            .map(|(_, peer)| peer)
            .collect()
    }

    /// Handle a datagram, returning each peer found with the info hash it was
    /// found for, so the engine can hand it to that torrent only (FR-25).
    pub fn on_datagram_for(&mut self, from: SocketAddr, data: &[u8]) -> Vec<(NodeId, PeerAddr)> {
        self.clock += 1;
        let from_peer = PeerAddr::from_socket(from);
        let message = match protocol::decode(data) {
            Ok(m) => m,
            Err(_) => {
                // A malformed or oversized datagram is dropped and counted
                // (NFR-26); nothing is allocated from its contents.
                self.counters.malformed_dropped += 1;
                return Vec::new();
            }
        };

        match message {
            Message::Response {
                transaction,
                id,
                nodes,
                values,
                ip: reported,
            } => {
                // An answer counts only for a query in flight, and only from
                // the address that query went to. Anything else (a guessed
                // transaction id, a spoofed source) is dropped before any of
                // its nodes can reach the table.
                let Some(p) = self.take_pending(transaction, from) else {
                    self.counters.unmatched_dropped += 1;
                    return Vec::new();
                };
                self.counters.responses_received += 1;
                if let Some(ours) = reported {
                    self.vote_external(from.ip(), ours.to_socket().ip());
                }
                // The node answered, so it is alive; remember it if it named
                // itself. The id is kept for the token bookkeeping below.
                let responder = id;
                if let Some(node_id) = responder {
                    let contact = Contact::new(node_id, from_peer, self.clock);
                    if self.table.insert(contact) {
                        self.counters.nodes_discovered += 1;
                    }
                }
                // Any nodes it returned go straight into the table.
                let mut fresh = Vec::new();
                for n in nodes {
                    fresh.push(n);
                }
                for n in fresh {
                    if self
                        .table
                        .insert(Contact::new(n.id, n.addr, self.clock))
                    {
                        self.counters.nodes_discovered += 1;
                    }
                }

                let mut found = Vec::new();
                {
                    for v in &values {
                        match v {
                            CompactInfo::Peer(addr) => {
                                if let Some(lookup) = self.lookups.get_mut(&p.target) {
                                    if lookup.peers.len() < MAX_LOOKUP_PEERS && !lookup.peers.contains(addr) {
                                        lookup.peers.push(*addr);
                                        found.push((p.target, *addr));
                                        self.counters.peers_discovered += 1;
                                    }
                                }
                            }
                            CompactInfo::Token(value) => {
                                // A token is only valid at the node that
                                // issued it, so it is cached against that
                                // node's own id, not the target's.
                                let issuer = responder.or_else(|| node_id_of(&from));
                                self.store_token(p.target, issuer, *value);
                            }
                        }
                    }
                }
                found
            }
            Message::Error { transaction, .. } => {
                if self.take_pending(transaction, from).is_some() {
                    self.counters.errors_received += 1;
                } else {
                    self.counters.unmatched_dropped += 1;
                }
                Vec::new()
            }
            // A query from another node. This client does not serve the DHT,
            // so it answers with an error rather than pretending to be a node.
            Message::Query { transaction, .. } => {
                self.answer_error(from, transaction);
                Vec::new()
            }
        }
    }

    /// Count a node's report of our address (BEP 42). Once
    /// [`EXTERNAL_IP_VOTES`] networks agree on an address our id does not
    /// match, the id is moved to one that does, keeping its free bits.
    fn vote_external(&mut self, voter: std::net::IpAddr, ours: std::net::IpAddr) {
        if crate::secure::exempt(ours) || crate::secure::exempt(voter) {
            return;
        }
        let ours = ours.to_canonical();
        if self.votes.len() >= MAX_VOTED_ADDRESSES && !self.votes.contains_key(&ours) {
            self.votes.clear();
        }
        let voters = self.votes.entry(ours).or_default();
        voters.insert(crate::secure::network_of(voter));
        if voters.len() < EXTERNAL_IP_VOTES {
            return;
        }
        self.votes.clear();
        if crate::secure::is_secure_id(&self.self_id, ours) {
            return;
        }
        let id = crate::secure::secure_id_for(ours, &self.self_id);
        self.adopt_id(id);
        underpass_log::info!("DHT: node id moved to match our address (BEP 42)");
    }

    /// Take `id` as this node's own, keeping the contacts the new table
    /// still has room for.
    fn adopt_id(&mut self, id: NodeId) {
        let contacts = self.table.contacts();
        self.self_id = id;
        self.table = RoutingTable::new(id);
        for c in contacts {
            self.table.insert(c);
        }
        self.id_changed = true;
    }

    /// The new id, once, after it changed: the owner saves it.
    pub fn take_id_change(&mut self) -> Option<NodeId> {
        std::mem::take(&mut self.id_changed).then_some(self.self_id)
    }

    /// Build the error reply sent to a node that queried this client.
    ///
    /// The reply is queued here and drained by `tick`, so the engine owns the
    /// socket rather than this client sending on its own.
    fn answer_error(&mut self, to: SocketAddr, transaction: [u8; 2]) {
        let msg = protocol::encode_error(transaction, 203, "not a DHT node");
        self.pending_outbox.push((to, msg));
    }

    /// Advance the clock, retire stale nodes, and hand over any replies the
    /// client queued.
    pub fn tick(&mut self, outbox: &mut Outbox) {
        self.clock += 1;
        self.expire_pending();
        // A node silent past the timeout is dropped, which bounds the table
        // (NFR-8).
        self.table.prune(self.clock, crate::routing::STALE_AFTER);
        // Lookups that have run enough rounds are finished, so the engine can
        // stop asking for peers it will never get.
        for lookup in self.lookups.values_mut() {
            if lookup.rounds >= MAX_LOOKUP_ROUNDS {
                lookup.complete = true;
            }
        }
        // Hand the queued replies to the caller, which owns the socket.
        outbox.to_send.append(&mut self.pending_outbox);
    }

    /// Peers found for an info hash so far.
    pub fn peers_for(&self, info_hash: &NodeId) -> &[PeerAddr] {
        self.lookups
            .get(info_hash)
            .map(|l| l.peers.as_slice())
            .unwrap_or(&[])
    }

    /// True when a lookup has finished and no peers came of it.
    pub fn lookup_finished(&self, info_hash: &NodeId) -> bool {
        self.lookups.get(info_hash).is_some_and(|l| l.complete)
    }

    /// Drop a finished lookup, so its peer list does not accumulate.
    pub fn forget(&mut self, info_hash: &NodeId) {
        self.lookups.remove(info_hash);
        self.queried.remove(info_hash);
        self.tokens.retain(|(h, _)| h != info_hash);
    }

    /// Start a lookup, marking it active.
    pub fn begin_lookup(&mut self, info_hash: &NodeId) {
        let lookup = self.lookups.entry(*info_hash).or_default();
        lookup.complete = false;
        lookup.rounds = 0;
        // A fresh search may ask every node again: the table has moved on.
        self.queried.remove(info_hash);
    }

    /// Count a round for an active lookup, completing it at the bound.
    pub fn advance_lookup(&mut self, info_hash: &NodeId) {
        if let Some(lookup) = self.lookups.get_mut(info_hash) {
            lookup.rounds = lookup.rounds.saturating_add(1);
            if lookup.rounds >= MAX_LOOKUP_ROUNDS {
                lookup.complete = true;
            }
        }
    }

    /// Cache a token for a node, capped at `MAX_TOKENS` per hash (NFR-8).
    fn store_token(&mut self, info_hash: NodeId, node: Option<NodeId>, value: TokenValue) {
        let Some(node) = node else { return };
        let entry = if let Some(e) = self.tokens.iter_mut().find(|(h, _)| *h == info_hash) {
            e
        } else {
            self.tokens.push((info_hash, Vec::new()));
            self.tokens.last_mut().expect("just pushed")
        };
        // One token per node: a repeat refreshes it.
        entry.1.retain(|t| t.node != node);
        if entry.1.len() < MAX_TOKENS {
            entry.1.push(Token { node, value });
        } else if let Some(first) = entry.1.first_mut() {
            // At the cap, the oldest token is replaced.
            first.node = node;
            first.value = value;
        }
    }

    /// The node id the client should use for a peer that did not send one.
    /// Bittorrent DHT derives it from the source address.
    fn find_contact(&self, id: &NodeId) -> Option<SocketAddr> {
        let closest = self.table.closest(id, 64);
        closest
            .iter()
            .find(|c| c.id == *id)
            .map(|c| c.addr.to_socket())
    }

    /// A random transaction id not already in flight, so an off-path
    /// sender cannot guess the next one (BEP 5 leaves the choice to the
    /// client).
    fn next_transaction(&mut self) -> [u8; 2] {
        let txn = loop {
            let mut txn = [0u8; 2];
            if getrandom::getrandom(&mut txn).is_err() {
                // No system randomness: fall back to the clock, still varying.
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos());
                txn = [(nanos >> 8) as u8, nanos as u8];
            }
            if !self.pending.contains_key(&txn) {
                break txn;
            }
        };
        self.last_transaction = txn;
        txn
    }

    /// Retire the query `transaction` names, if it went to `from`.
    fn take_pending(&mut self, transaction: [u8; 2], from: SocketAddr) -> Option<PendingQuery> {
        let (to, _) = self.pending.get(&transaction)?;
        if !same_node(*to, from) {
            return None;
        }
        self.sent_at.remove(&transaction);
        self.pending.remove(&transaction).map(|(_, query)| query)
    }
}

/// Whether two addresses are the same node: equal, with an IPv4-mapped IPv6
/// address taken as the IPv4 one, as a dual-stack socket reports it.
fn same_node(a: SocketAddr, b: SocketAddr) -> bool {
    let canonical = |addr: SocketAddr| (addr.ip().to_canonical(), addr.port());
    canonical(a) == canonical(b)
}

/// The node id implied by a source address, used when a response omits one.
fn node_id_of(addr: &SocketAddr) -> Option<NodeId> {
    Some(crate::routing::node_id_for(addr))
}

/// How many networks must report the same address of ours before the id
/// is moved to match it (BEP 42).
pub const EXTERNAL_IP_VOTES: usize = 3;
/// Distinct reported addresses kept before the count starts over.
const MAX_VOTED_ADDRESSES: usize = 16;

/// How many nodes a `get_peers` or `find_node` query contacts at once.
const QUERY_FANOUT: usize = 8;
/// How many nodes one announce is sent to.
const ANNOUNCE_FANOUT: usize = 8;
/// How many rounds a peer lookup runs before it is declared finished.
pub const MAX_LOOKUP_ROUNDS: u8 = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn id(n: u8) -> NodeId {
        [n; 20]
    }

    fn socket(last: u8) -> SocketAddr {
        format!("10.0.0.{last}:6881").parse().unwrap()
    }

    #[test]
    fn an_unanswered_round_expires_and_the_next_asks_new_nodes() {
        // A query nobody answers used to stay pending forever, which both
        // grew the map and stopped the lookup from ever sending again.
        let mut d = Dht::new();
        for n in 1..=40u8 {
            let mut node = [0u8; 20];
            node[0] = n.wrapping_mul(37);
            node[19] = n;
            d.table.insert(Contact::new(node, PeerAddr::from_socket(socket(n)), 0));
        }
        assert!(d.table().contact_count() > QUERY_FANOUT, "enough nodes for two rounds");
        let target = id(0x55);
        d.begin_lookup(&target);

        let mut first = Outbox::default();
        assert!(d.get_peers(&target, &mut first), "the first round goes out");
        let mut again = Outbox::default();
        assert!(!d.get_peers(&target, &mut again), "a round waits on its answers");
        assert!(again.to_send.is_empty());

        d.expire_pending_at(Instant::now() + QUERY_TIMEOUT + Duration::from_secs(1));
        assert!(d.pending.is_empty() && d.sent_at.is_empty(), "the silent queries expired");

        let mut second = Outbox::default();
        assert!(d.get_peers(&target, &mut second), "the lookup moves on");
        let asked: HashSet<SocketAddr> = first.to_send.iter().map(|(a, _)| *a).collect();
        assert!(
            second.to_send.iter().all(|(a, _)| !asked.contains(a)),
            "the second round asks nodes the first did not"
        );
    }

    #[test]
    fn a_found_peer_carries_the_info_hash_it_was_found_for() {
        let mut d = Dht::new();
        let target = id(0x42);
        d.begin_lookup(&target);
        d.track(
            [0, 7],
            socket(3),
            PendingQuery {
                target,
                transaction: [0, 7],
                kind: QueryKind::GetPeers,
            },
        );
        // A get_peers response carrying one compact peer (BEP 5).
        let peer: [u8; 6] = [192, 0, 2, 9, 0x1A, 0xE1];
        let mut body = b"d1:rd2:id20:".to_vec();
        body.extend_from_slice(&[0x11; 20]);
        body.extend_from_slice(b"6:valuesl6:");
        body.extend_from_slice(&peer);
        body.extend_from_slice(b"ee1:t2:");
        body.extend_from_slice(&[0, 7]);
        body.extend_from_slice(b"1:y1:re");
        let found = d.on_datagram_for(socket(3), &body);
        assert_eq!(found.len(), 1, "one peer decoded");
        assert_eq!(found[0].0, target);
        assert_eq!(found[0].1.to_socket(), "192.0.2.9:6881".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn a_new_client_is_not_bootstrapped() {
        let d = Dht::new();
        assert!(!d.is_bootstrapped());
        assert_eq!(d.active_lookups(), 0);
    }

    #[test]
    fn bootstrap_seeds_the_table_and_sends_queries() {
        let mut d = Dht::new();
        // With no resolvable hosts the bootstrap list is empty, so seed one
        // manually: this test is about the query, not DNS.
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        let out = d.bootstrap();
        assert!(!out.is_empty(), "a bootstrap query is issued");
        assert!(d.table().contact_count() >= 1, "the table is seeded");
        assert!(d.counters().queries_sent >= 1);
    }

    #[test]
    fn a_get_peers_query_is_sent_to_the_closest_nodes() {
        let mut d = Dht::new();
        for i in 1..5u8 {
            d.bootstrap_add(id(i), PeerAddr::from_socket(socket(i)));
        }
        d.bootstrap();
        let mut outbox = Outbox::default();
        let target = id(0x40);
        d.begin_lookup(&target);
        d.get_peers(&target, &mut outbox);
        assert!(!outbox.to_send.is_empty(), "a get_peers is issued");
        assert!(d.counters().queries_sent > 0);
    }

    #[test]
    fn a_response_contributes_peers_to_the_lookup() {
        let mut d = Dht::new();
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        d.bootstrap();
        let target = id(0x40);
        // A lookup must be running for a response to be attributed to it: the
        // transaction id links the response back to the query that asked.
        let mut outbox = Outbox::default();
        d.begin_lookup(&target);
        d.get_peers(&target, &mut outbox);
        let sent = d.last_transaction_sent();

        // The node answers with a peer.
        let peer = PeerAddr::new(Ipv4Addr::new(9, 9, 9, 9), 51413);
        let values = vec![CompactInfo::Peer(peer)];
        let msg = protocol::encode_response(sent, &id(1), &[], &values);

        let found = d.on_datagram(socket(1), &msg);
        assert_eq!(found, vec![peer], "the peer is reported");
        assert!(d.peers_for(&target).contains(&peer));
        assert_eq!(d.counters().peers_discovered, 1);
    }

    #[test]
    fn a_response_adds_the_returning_node_to_the_table() {
        let mut d = Dht::new();
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        d.bootstrap();
        let sent = d.last_transaction_sent();
        // The node asked names a node we have never met.
        d.on_datagram(socket(1), &nodes_response(sent));
        assert!(d.table().contact_count() >= 2, "the new node is remembered");
    }

    #[test]
    fn a_token_from_get_peers_enables_an_announce() {
        let mut d = Dht::new();
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        d.bootstrap();
        let target = id(0x40);
        let mut outbox = Outbox::default();
        d.begin_lookup(&target);
        d.get_peers(&target, &mut outbox);
        let sent = d.last_transaction_sent();

        // A get_peers response carries a token instead of peers. Real nodes
        // choose the length; libtorrent's is four bytes.
        let token = TokenValue::from_slice(&[0xAB, 0xCD, 0x01, 0x02]).unwrap();
        let values = vec![CompactInfo::Token(token)];
        let msg = protocol::encode_response(sent, &id(1), &[], &values);
        d.on_datagram(socket(1), &msg);

        // The announce now goes out, presenting the token byte for byte under
        // the `info_hash` key (BEP 5).
        let mut outbox = Outbox::default();
        d.announce_peer(&target, 6881, &mut outbox);
        assert!(!outbox.to_send.is_empty(), "an announce was sent");
        assert!(d.counters().announces_sent >= 1);
        let (_, wire) = &outbox.to_send[0];
        let mut expect_token = b"5:token4:".to_vec();
        expect_token.extend_from_slice(&[0xAB, 0xCD, 0x01, 0x02]);
        assert!(
            wire.windows(expect_token.len()).any(|w| w == expect_token.as_slice()),
            "the raw token is on the wire"
        );
        assert!(
            wire.windows(13).any(|w| w == b"9:info_hash20"),
            "the hash is sent as info_hash"
        );
    }

    #[test]
    fn a_malformed_datagram_is_dropped_and_counted() {
        let mut d = Dht::new();
        let found = d.on_datagram(socket(1), b"not bencode at all");
        assert!(found.is_empty());
        assert_eq!(d.counters().malformed_dropped, 1);
    }

    #[test]
    fn an_oversized_datagram_is_dropped_without_parsing() {
        // NFR-26: a node cannot force a large allocation.
        let mut d = Dht::new();
        let big = vec![b'd'; protocol::MAX_MESSAGE_BYTES * 4];
        d.on_datagram(socket(1), &big);
        assert_eq!(d.counters().malformed_dropped, 1);
    }

    #[test]
    fn an_error_response_retires_the_query() {
        let mut d = Dht::new();
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        d.bootstrap();
        let sent = d.last_transaction_sent();
        let msg = protocol::encode_error(sent, 203, "nope");
        d.on_datagram(socket(1), &msg);
        assert_eq!(d.counters().errors_received, 1);
    }

    #[test]
    fn an_incoming_query_is_answered_with_an_error() {
        // This client does not serve the DHT, so it must not pretend to.
        let mut d = Dht::new();
        let q = protocol::encode_query([9, 9], QueryType::Ping, &id(2), None, None, None);
        d.on_datagram(socket(2), &q);
        let mut outbox = Outbox::default();
        d.tick(&mut outbox);
        assert!(
            outbox.to_send.iter().any(|(to, _)| *to == socket(2)),
            "an error was queued for the querying node"
        );
    }

    #[test]
    fn a_lookup_completes_after_its_rounds() {
        let mut d = Dht::new();
        let target = id(0x40);
        d.begin_lookup(&target);
        assert!(!d.lookup_finished(&target));
        for _ in 0..MAX_LOOKUP_ROUNDS {
            d.advance_lookup(&target);
        }
        assert!(d.lookup_finished(&target));
    }

    #[test]
    fn the_token_cache_is_bounded() {
        let mut d = Dht::new();
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        d.bootstrap();
        let target = id(0x40);
        let mut outbox = Outbox::default();
        d.begin_lookup(&target);
        d.get_peers(&target, &mut outbox);
        for i in 0..(MAX_TOKENS as u8) + 10 {
            let sent = d.last_transaction_sent();
            let msg = protocol::encode_response(
                sent,
                &id(i.wrapping_add(1)),
                &[],
                &[CompactInfo::Token([i; 16].into())],
            );
            d.on_datagram(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, i + 1)), 6881), &msg);
        }
        let stored = d.tokens.iter().find(|(h, _)| *h == target).map(|(_, t)| t.len());
        assert!(
            stored.is_some_and(|n| n <= MAX_TOKENS),
            "tokens are capped: {stored:?}"
        );
    }

    #[test]
    fn forgetting_a_lookup_drops_its_peers_and_tokens() {
        let mut d = Dht::new();
        d.bootstrap_add(id(1), PeerAddr::from_socket(socket(1)));
        d.bootstrap();
        let target = id(0x40);
        let mut outbox = Outbox::default();
        d.begin_lookup(&target);
        d.get_peers(&target, &mut outbox);
        let sent = d.last_transaction_sent();
        let msg = protocol::encode_response(
            sent,
            &id(1),
            &[],
            &[CompactInfo::Peer(PeerAddr::new(Ipv4Addr::new(9, 9, 9, 9), 1))],
        );
        d.on_datagram(socket(1), &msg);
        assert!(!d.peers_for(&target).is_empty());
        d.forget(&target);
        assert!(d.peers_for(&target).is_empty());
    }

    #[test]
    fn the_table_does_not_grow_without_bound_under_a_flood() {
        // NFR-8: many distinct responding nodes must not let the table exceed
        // its bucket ceiling.
        let mut d = Dht::new();
        for i in 0..5_000u32 {
            let mut node = [0u8; 20];
            node[..4].copy_from_slice(&i.to_be_bytes());
            let msg = protocol::encode_response([0, 0], &node, &[], &[]);
            d.on_datagram(
                SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(10, (i >> 8) as u8, i as u8, 1)),
                    1000 + (i % 60000) as u16,
                ),
                &msg,
            );
        }
        assert!(d.table().bucket_count() <= crate::routing::MAX_BUCKETS);
    }

    /// A find_node response from node `[0x11; 20]` naming one other node.
    fn nodes_response(transaction: [u8; 2]) -> Vec<u8> {
        let mut body = b"d1:rd2:id20:".to_vec();
        body.extend_from_slice(&[0x11; 20]);
        body.extend_from_slice(b"5:nodes26:");
        body.extend_from_slice(&[0x22; 20]);
        body.extend_from_slice(&[198, 51, 100, 7, 0x1A, 0xE1]);
        body.extend_from_slice(b"e1:t2:");
        body.extend_from_slice(&transaction);
        body.extend_from_slice(b"1:y1:re");
        body
    }

    fn one_query_to(to: SocketAddr) -> (Dht, [u8; 2]) {
        let mut d = Dht::new();
        d.table.insert(Contact::new([0x33; 20], PeerAddr::from_socket(to), 0));
        let target = id(0x44);
        d.begin_lookup(&target);
        let mut out = Outbox::default();
        assert!(d.get_peers(&target, &mut out));
        assert_eq!(out.to_send.len(), 1);
        assert_eq!(out.to_send[0].0, to);
        let txn = d.last_transaction_sent();
        (d, txn)
    }

    #[test]
    fn a_response_from_the_queried_node_is_taken() {
        let (mut d, txn) = one_query_to(socket(5));
        let before = d.table().contact_count();
        d.on_datagram_for(socket(5), &nodes_response(txn));
        assert!(d.pending.is_empty(), "the query is retired");
        assert_eq!(d.table().contact_count(), before + 2, "the responder and the node it named");
        assert_eq!(d.counters().responses_received, 1);
    }

    #[test]
    fn a_response_from_another_address_is_dropped() {
        // The right transaction id from the wrong source: a spoofer that
        // saw or guessed the id must not fill the table.
        let (mut d, txn) = one_query_to(socket(5));
        let before = d.table().contact_count();
        d.on_datagram_for(socket(6), &nodes_response(txn));
        assert_eq!(d.table().contact_count(), before, "no node added");
        assert_eq!(d.pending.len(), 1, "the real answer can still come");
        assert_eq!(d.counters().unmatched_dropped, 1);
        assert_eq!(d.counters().responses_received, 0);
    }

    #[test]
    fn a_response_to_no_query_is_dropped() {
        let (mut d, txn) = one_query_to(socket(5));
        let before = d.table().contact_count();
        let other = [txn[0] ^ 0xFF, txn[1]];
        d.on_datagram_for(socket(5), &nodes_response(other));
        assert_eq!(d.table().contact_count(), before);
        assert_eq!(d.counters().unmatched_dropped, 1);
        // An unsolicited error does not retire the real query either.
        let mut error = b"d1:eli201e5:Errore1:t2:".to_vec();
        error.extend_from_slice(&txn);
        error.extend_from_slice(b"1:y1:ee");
        d.on_datagram_for(socket(6), &error);
        assert_eq!(d.pending.len(), 1);
        assert_eq!(d.counters().unmatched_dropped, 2);
    }

    #[test]
    fn transaction_ids_are_not_sequential() {
        let mut d = Dht::new();
        let ids: Vec<[u8; 2]> = (0..64).map(|_| d.next_transaction()).collect();
        let sequential = ids.windows(2).filter(|w| u16::from_be_bytes(w[1]) == u16::from_be_bytes(w[0]).wrapping_add(1)).count();
        assert!(sequential < 8, "{sequential} of 63 steps were +1");
        assert!(ids.iter().any(|t| t[0] != 0), "the high byte varies");
    }

    #[test]
    fn a_client_keeps_the_id_it_is_given() {
        assert_eq!(*Dht::with_id([7; 20]).self_id(), [7; 20]);
        assert_ne!(Dht::new().self_id(), Dht::new().self_id());
    }
    #[test]
    fn agreeing_reports_of_our_address_move_the_id_to_match_it() {
        let ours: std::net::IpAddr = "81.2.3.4".parse().unwrap();
        let mut d = Dht::with_id([0x10; 20]);
        assert!(!crate::secure::is_secure_id(d.self_id(), ours));
        let nodes: Vec<SocketAddr> = (1..=EXTERNAL_IP_VOTES as u8)
            .map(|n| SocketAddr::from(([90, n, 0, 1], 6881)))
            .collect();
        for (i, n) in nodes.iter().enumerate() {
            d.bootstrap_add([0x60 + i as u8; 20], PeerAddr::from_socket(*n));
        }
        let queries = d.bootstrap();
        assert_eq!(queries.len(), nodes.len());
        for (i, (to, query)) in queries.iter().enumerate() {
            let Ok(Message::Query { transaction, .. }) = protocol::decode(query) else {
                panic!("a query went out");
            };
            let mut body = b"d2:ip6:".to_vec();
            body.extend_from_slice(&[81, 2, 3, 4, 0x1A, 0xE1]);
            body.extend_from_slice(b"1:rd2:id20:");
            body.extend_from_slice(&[0x60 + i as u8; 20]);
            body.extend_from_slice(b"e1:t2:");
            body.extend_from_slice(&transaction);
            body.extend_from_slice(b"1:y1:re");
            let before = d.take_id_change();
            assert!(before.is_none(), "no change before {EXTERNAL_IP_VOTES} networks agree");
            d.on_datagram_for(*to, &body);
        }
        let moved = d.take_id_change().expect("the id moved");
        assert!(crate::secure::is_secure_id(&moved, ours));
        assert_eq!(d.self_id(), &moved);
        assert_eq!(d.table().self_id(), &moved);
        assert_eq!(d.table().contact_count(), nodes.len(), "the nodes it knew are kept");
        assert!(d.take_id_change().is_none(), "taken once");
    }
}
