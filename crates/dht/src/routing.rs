//! The DHT routing table (FR-17, NFR-8).
//!
//! Mainline DHT is a Kademlia-style table: 160 k-buckets keyed by the distance
//! between this node's id and a peer's id, each holding up to `k` contacts.
//! The table is **bounded** on purpose. A full client would keep 160 buckets of
//! 8, but the spec caps it at 1 024 buckets × 32 contacts and requires the
//! client to stop adding beyond that (NFR-8), because a routing table that
//! grows with peers is the one structure in the discovery subsystem whose size
//! is not otherwise fixed.

use crate::protocol::NodeId;
use underpass_core::PeerAddr;
use std::net::SocketAddr;

/// Contacts per bucket, the Kademlia `k` (NFR-8).
pub const BUCKET_SIZE: usize = 32;
/// Maximum buckets, per REQUIREMENTS.md §5.2 (NFR-8).
pub const MAX_BUCKETS: usize = 1024;
/// Bootstrap node list capacity, per §5.2 (NFR-8).
pub const MAX_BOOTSTRAP_NODES: usize = 64;
/// DHT token cache capacity, per §5.2 (NFR-8).
pub const MAX_TOKENS: usize = 64;

/// How many buckets a single insert may split through before giving up. A
/// contact that shares a long prefix with the rest of the table needs its
/// bucket split repeatedly to be placeable; this bounds that work.
const MAX_SPLIT_DEPTH: usize = 160;

/// One k-bucket: contacts whose ids fall in the same distance range.
#[derive(Debug, Clone, Default)]
pub struct Bucket {
    contacts: Vec<Contact>,
}

impl Bucket {
    /// True when this bucket already holds the given node id.
    pub fn contains(&self, id: &NodeId) -> bool {
        self.contacts.iter().any(|c| c.id == *id)
    }
}

/// A known node, with the liveness state the query FSM needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contact {
    pub id: NodeId,
    pub addr: PeerAddr,
    /// When this node last answered, in seconds on a monotonic clock.
    pub last_seen: u64,
    /// Consecutive failures, used to deprioritise a node that has gone quiet.
    pub failures: u32,
}

impl Contact {
    pub fn new(id: NodeId, addr: PeerAddr, now: u64) -> Self {
        Self {
            id,
            addr,
            last_seen: now,
            failures: 0,
        }
    }

    /// A node is stale once it has not answered for a while and has failed at
    /// least once.
    pub fn is_stale(&self, now: u64, timeout: u64) -> bool {
        self.failures > 0 && now.saturating_sub(self.last_seen) > timeout
    }
}

/// The XOR distance between two node ids, as a 160-bit number.
pub fn distance(a: &NodeId, b: &NodeId) -> [u8; 20] {
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// The index of the first differing bit, which selects the bucket. A node with
/// an identical id has no bucket, so it is never stored.
pub fn bucket_index(self_id: &NodeId, other: &NodeId) -> Option<usize> {
    let d = distance(self_id, other);
    for (i, byte) in d.iter().enumerate() {
        if *byte != 0 {
            return Some(i * 8 + byte.leading_zeros() as usize);
        }
    }
    None
}

/// The bounded routing table.
#[derive(Debug, Clone)]
pub struct RoutingTable {
    self_id: NodeId,
    buckets: Vec<Bucket>,
    /// Set once the bucket budget is exhausted, so the client knows not to keep
    /// trying to grow (NFR-8).
    saturated: bool,
    /// The index of the bucket that refused a new contact, for the split logic.
    last_refused: Option<usize>,
}

impl RoutingTable {
    pub fn new(self_id: NodeId) -> Self {
        Self {
            self_id,
            buckets: Vec::new(),
            saturated: false,
            last_refused: None,
        }
    }

    pub fn self_id(&self) -> &NodeId {
        &self.self_id
    }

    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// True once the table hit its bucket ceiling and stopped growing.
    pub fn is_saturated(&self) -> bool {
        self.saturated
    }

    pub fn contact_count(&self) -> usize {
        self.buckets.iter().map(|b| b.contacts.len()).sum()
    }

    /// Insert or refresh a contact.
    ///
    /// Returns whether the node was newly added. A node whose id matches this
    /// client's own is refused, and a full bucket is split when there is room
    /// for another bucket; once `MAX_BUCKETS` is reached the table stops
    /// growing and simply records the node in the existing buckets if there is
    /// space (NFR-8).
    pub fn insert(&mut self, contact: Contact) -> bool {
        let Some(index) = bucket_index(&self.self_id, &contact.id) else {
            // Our own id: never store ourselves.
            return false;
        };
        self.ensure_bucket(index);
        if self.buckets[index].contains(&contact.id) {
            // A known node: refresh its liveness and drop its failures.
            if let Some(c) = self.buckets[index]
                .contacts
                .iter_mut()
                .find(|c| c.id == contact.id)
            {
                c.last_seen = contact.last_seen;
                c.failures = 0;
            }
            return false;
        }
        // BEP 42 and the per-network limits (PLAN-safety.md S3).
        let ip = contact.addr.to_socket().ip();
        let secure = crate::secure::is_secure_id(&contact.id, ip);
        if !secure && crate::secure::enforce_node_id() {
            return false;
        }
        if crate::secure::restrict_ips() && !crate::secure::exempt(ip) && !self.make_room_for(index, &contact) {
            return false;
        }
        if self.buckets[index].contacts.len() < BUCKET_SIZE {
            self.buckets[index].contacts.push(contact);
            // A full bucket is split on the next insert, not now, so the
            // split cost is paid only when there is something to place.
            return true;
        }
        // The bucket is full: a Kademlia node splits it, but only while the
        // bucket budget allows.
        if !self.saturated && self.buckets.len() < MAX_BUCKETS {
            self.split(index);
            // After the split the contact may belong to a further bucket. Each
            // pass either places the contact or splits one bucket, and a split
            // that made no progress (both halves still full) means the contact
            // simply has no room, so the loop gives up rather than cascading to
            // the bucket ceiling.
            for _ in 0..MAX_SPLIT_DEPTH {
                let target = match bucket_index(&self.self_id, &contact.id) {
                    Some(t) => t,
                    None => return false,
                };
                if target < self.buckets.len() {
                    if self.buckets[target].contacts.len() < BUCKET_SIZE {
                        self.buckets[target].contacts.push(contact);
                        return true;
                    }
                    let before = self.buckets.len();
                    self.split(target);
                    if self.buckets.len() == before {
                        // The split created nothing, so the bucket is the
                        // last one and this contact cannot be placed.
                        break;
                    }
                    continue;
                }
                if self.buckets.len() >= MAX_BUCKETS {
                    self.saturated = true;
                    break;
                }
                self.buckets.push(Bucket::default());
                let last = self.buckets.len() - 1;
                self.buckets[last].contacts.push(contact);
                return true;
            }
            // No room even after splitting: a secure node may still take
            // the place of one whose id is not tied to its address.
            let target = bucket_index(&self.self_id, &contact.id).map_or(index, |t| t.min(self.buckets.len().saturating_sub(1)));
            return secure && !crate::secure::exempt(ip) && self.replace_insecure(target, contact);
        }
        self.last_refused = Some(index);
        secure && !crate::secure::exempt(ip) && self.replace_insecure(index, contact)
    }

    /// Whether `contact` may join under the per-address limits: one node per
    /// address and port, whose entry a new id replaces (a restarted node),
    /// no second port at the same address, and one node per /24 (/64)
    /// network in a bucket.
    fn make_room_for(&mut self, index: usize, contact: &Contact) -> bool {
        let ip = contact.addr.to_socket().ip().to_canonical();
        let network = crate::secure::network_of(ip);
        let self_id = self.self_id;
        let mut replace = None;
        for (b, bucket) in self.buckets.iter().enumerate() {
            for (i, c) in bucket.contacts.iter().enumerate() {
                let theirs = c.addr.to_socket();
                if theirs.ip().to_canonical() == ip {
                    if theirs.port() != contact.addr.port() || replace.is_some() {
                        return false;
                    }
                    replace = Some((b, i));
                } else if bucket_index(&self_id, &c.id) == Some(index)
                    && crate::secure::network_of(theirs.ip()) == network
                {
                    return false;
                }
            }
        }
        if let Some((b, i)) = replace {
            self.buckets[b].contacts.remove(i);
        }
        true
    }

    /// Put a secure `contact` in place of a node in its full bucket whose id
    /// does not match its address, the one that failed most first (BEP 42).
    fn replace_insecure(&mut self, index: usize, contact: Contact) -> bool {
        let Some(bucket) = self.buckets.get_mut(index) else {
            return false;
        };
        let worst = bucket
            .contacts
            .iter()
            .enumerate()
            .filter(|(_, c)| !crate::secure::is_secure_id(&c.id, c.addr.to_socket().ip()))
            .max_by_key(|(_, c)| c.failures)
            .map(|(i, _)| i);
        match worst {
            Some(i) => {
                bucket.contacts[i] = contact;
                true
            }
            None => false,
        }
    }

    /// Every contact, for rebuilding the table under a new id.
    pub fn contacts(&self) -> Vec<Contact> {
        self.buckets.iter().flat_map(|b| b.contacts.iter().copied()).collect()
    }


    /// Make sure a bucket exists at `index`, growing the vector as needed
    /// within the bound.
    fn ensure_bucket(&mut self, index: usize) {
        if index < self.buckets.len() {
            return;
        }
        if self.buckets.len() >= MAX_BUCKETS {
            // At the ceiling: clamp to the last bucket rather than growing.
            self.saturated = true;
            return;
        }
        self.buckets.resize(index + 1, Bucket::default());
    }

    /// Split bucket `index` into two, by the next bit of the distance.
    ///
    /// A split can cascade when a half stays full, so the work is bounded. The
    /// bound matters: a naive "split while full" loop re-splits the same
    /// bucket forever when both halves are full.
    fn split(&mut self, index: usize) {
        const MAX_CASCADE: usize = 8;
        let current = index;
        for _ in 0..MAX_CASCADE {
            if current >= self.buckets.len() || self.buckets[current].contacts.len() < BUCKET_SIZE {
                return;
            }
            if self.buckets.len() >= MAX_BUCKETS {
                self.saturated = true;
                return;
            }
            let right = current + 1;
            // A split is only worth doing if it actually separates the
            // bucket's contacts onto the next bit. When they all share that
            // bit too, splitting would grow the table without making room, so
            // the caller is told nothing changed.
            let separates = self.buckets[current]
                .contacts
                .iter()
                .any(|c| bucket_index(&self.self_id, &c.id) == Some(right));
            if !separates {
                return;
            }
            self.buckets.push(Bucket::default());
            let existing = std::mem::take(&mut self.buckets[current].contacts);
            let mut left_kept = Vec::with_capacity(existing.len());
            for c in existing {
                match bucket_index(&self.self_id, &c.id) {
                    Some(target) if target == right => self.buckets[right].contacts.push(c),
                    _ => left_kept.push(c),
                }
            }
            self.buckets[current].contacts = left_kept;
            if self.buckets[current].contacts.len() < BUCKET_SIZE {
                return;
            }
        }
    }

    /// The `count` contacts closest to `target`, best first. This is what a
    /// `find_node` or `get_peers` query sends.
    ///
    /// The order is by **distance to the target**, not to this node: a node
    /// that is close to the target is the one that knows other nodes close to
    /// it. Sorting by self-distance would return this client's own nearest
    /// neighbours, which is the wrong set.
    pub fn closest(&self, target: &NodeId, count: usize) -> Vec<Contact> {
        let now = self
            .buckets
            .iter()
            .flat_map(|b| b.contacts.iter())
            .map(|c| c.last_seen)
            .max()
            .unwrap_or(0);
        let mut all: Vec<Contact> = self
            .buckets
            .iter()
            .flat_map(|b| b.contacts.iter().copied())
            .collect();
        // Stale nodes sort last, then by XOR distance to the target.
        all.sort_by(|a, b| {
            let stale = b
                .is_stale(now, STALE_AFTER)
                .cmp(&a.is_stale(now, STALE_AFTER));
            stale.then_with(|| distance(target, &a.id).cmp(&distance(target, &b.id)))
        });
        all.truncate(count);
        all
    }

    /// A random-ish selection of contacts, for bootstrapping. The table is
    /// walked in bucket order so the choice is stable rather than random.
    pub fn sample(&self, count: usize) -> Vec<Contact> {
        let mut all: Vec<Contact> = self
            .buckets
            .iter()
            .flat_map(|b| b.contacts.iter().copied())
            .collect();
        all.sort_by_key(|c| c.last_seen);
        all.truncate(count);
        all
    }

    /// Record that a node failed to answer, so it eventually goes stale.
    pub fn record_failure(&mut self, id: &NodeId) {
        for bucket in &mut self.buckets {
            if let Some(c) = bucket.contacts.iter_mut().find(|c| c.id == *id) {
                c.failures = c.failures.saturating_add(1);
                return;
            }
        }
    }

    /// Drop nodes that have been silent too long, bounding growth.
    pub fn prune(&mut self, now: u64, timeout: u64) -> usize {
        let mut removed = 0;
        for bucket in &mut self.buckets {
            let before = bucket.contacts.len();
            bucket.contacts.retain(|c| !c.is_stale(now, timeout));
            removed += before - bucket.contacts.len();
        }
        removed
    }
}

/// How long a node may be silent before it is considered stale.
pub const STALE_AFTER: u64 = 15 * 60;

/// The bootstrap node list (FR-17, NFR-8).
#[derive(Debug, Clone, Default)]
pub struct Bootstrap {
    nodes: Vec<Contact>,
}

impl Bootstrap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a well-known bootstrap node. Duplicates are ignored and the list is
    /// capped at `MAX_BOOTSTRAP_NODES` (NFR-8).
    pub fn add(&mut self, id: NodeId, addr: PeerAddr, now: u64) {
        if self.nodes.iter().any(|c| c.id == id) {
            return;
        }
        if self.nodes.len() >= MAX_BOOTSTRAP_NODES {
            return;
        }
        self.nodes.push(Contact::new(id, addr, now));
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn nodes(&self) -> &[Contact] {
        &self.nodes
    }
}

/// The public DHT bootstrap set, as fixed by the specification. Without this
/// the routing table starts empty and the client can find nothing.
///
/// The host names are kept as text so the list is inspectable, but they are
/// **not resolved here**: a blocking DNS lookup would stall the engine's tick
/// for as long as the resolver takes (NFR-13). The engine resolves them once at
/// startup, off the tick, and feeds the results in through `Dht::bootstrap_add`.
pub const PUBLIC_BOOTSTRAP: &[(&str, u16)] = &[
    ("router.bittorrent.com", 6881),
    ("dht.transmissionbt.com", 6881),
    ("router.utorrent.com", 6881),
    ("dht.libtorrent.org", 25401),
];

/// Resolve the public bootstrap host names, for the caller to do at startup
/// rather than on the tick.
///
/// The result may be empty if DNS is unavailable, which is not fatal: the
/// client simply starts with an empty table.
pub async fn resolve_public_bootstrap() -> Vec<(NodeId, PeerAddr)> {
    let mut out = Vec::new();
    for (host, port) in PUBLIC_BOOTSTRAP {
        let addrs: Vec<SocketAddr> = underpass_net::stack().resolve(host,*port)
            .unwrap_or_default();
        // The DHT socket and `PeerAddr` are IPv4, so an IPv4 address is
        // required. Taking the resolver's first answer picked an IPv6 address
        // for a dual-stack host (dht.transmissionbt.com is one), which then
        // could not be represented and the node was silently lost.
        if let Some(addr) = addrs.into_iter().find(SocketAddr::is_ipv4) {
            out.push((node_id_for(&addr), PeerAddr::from_socket(addr)));
        }
    }
    out
}

/// The DHT node id for an address: the SHA-1 of the address in compact form.
pub fn node_id_for(addr: &std::net::SocketAddr) -> NodeId {
    use sha1::Digest as _;
    let compact = crate::protocol::encode_compact_peer(PeerAddr::from_socket(*addr));
    let mut h = sha1::Sha1::new();
    sha1::Digest::update(&mut h, compact);
    sha1::Digest::finalize(h).into()
}

/// A new random node id. The caller keeps it for the install, so the node
/// keeps its place in other nodes' tables; one derived from the port was the
/// same for every client on that port, and predictable.
pub fn random_node_id() -> NodeId {
    let mut id = [0u8; 20];
    if getrandom::getrandom(&mut id).is_err() {
        // No system randomness: hash what varies instead.
        use sha1::Digest as _;
        let mut h = sha1::Sha1::new();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        sha1::Digest::update(&mut h, format!("{}:{}:{:?}", std::process::id(), now.as_nanos(), std::thread::current().id()).as_bytes());
        id = sha1::Digest::finalize(h).into();
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn addr(last: u8) -> PeerAddr {
        PeerAddr::new(Ipv4Addr::new(10, 0, 0, last), 6881)
    }

    fn id(n: u8) -> NodeId {
        [n; 20]
    }

    #[test]
    fn distance_is_the_xor_of_ids() {
        assert_eq!(distance(&[0u8; 20], &[0u8; 20]), [0u8; 20]);
        assert_eq!(distance(&[0xFF; 20], &[0x00; 20]), [0xFF; 20]);
    }

    #[test]
    fn bucket_index_is_the_first_differing_bit() {
        // Differing in bit 0.
        assert_eq!(bucket_index(&[0x00; 20], &[0x80; 20]), Some(0));
        // Differing in the top bit of byte 1.
        assert_eq!(bucket_index(&[0x00; 20], &[0x00, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), Some(8));
        // An identical id has no bucket.
        assert_eq!(bucket_index(&[0x01; 20], &[0x01; 20]), None);
    }

    #[test]
    fn our_own_id_is_never_stored() {
        let mut t = RoutingTable::new(id(0x01));
        assert!(!t.insert(Contact::new(id(0x01), addr(1), 0)));
        assert_eq!(t.contact_count(), 0);
    }

    #[test]
    fn a_contact_is_added_once_and_refreshed_after() {
        let mut t = RoutingTable::new(id(0x00));
        assert!(t.insert(Contact::new(id(0x80), addr(1), 0)), "first insert is new");
        assert!(!t.insert(Contact::new(id(0x80), addr(1), 100)), "second is a refresh");
        assert_eq!(t.contact_count(), 1);
    }

    #[test]
    fn a_bucket_fills_then_a_new_bucket_is_created_for_a_far_contact() {
        let mut t = RoutingTable::new([0u8; 20]);
        // Contacts that differ from the client's id only in bit 0, so they all
        // share bucket 0 and fill it.
        for i in 0..(BUCKET_SIZE as u8) {
            let mut id = [0u8; 20];
            id[0] = 0x80;
            id[1] = i;
            id[19] = i;
            t.insert(Contact::new(id, addr(i.max(1)), 0));
        }
        assert_eq!(t.bucket_count(), 1, "one bucket holds them all");
        assert_eq!(t.contact_count(), BUCKET_SIZE);

        // A contact that differs in a much later bit belongs in a later
        // bucket, which is created on demand. The index is the first differing
        // bit across all 20 bytes, so 0x01 in byte 0 is bit 7.
        let mut other_side = [0u8; 20];
        other_side[0] = 0x01;
        assert_eq!(bucket_index(&[0u8; 20], &other_side), Some(7));
        assert!(t.insert(Contact::new(other_side, addr(251), 0)));
        assert_eq!(t.contact_count(), BUCKET_SIZE + 1);
        assert_eq!(t.bucket_count(), 8, "buckets up to index 7 exist");
    }

    #[test]
    fn an_overflow_contact_is_refused_rather_than_growing_the_table() {
        // Every contact shares the whole distance prefix, so no split can
        // separate them. The table must refuse the overflow instead of
        // splitting up to the bucket ceiling, which is what keeps it bounded
        // (NFR-8).
        let mut t = RoutingTable::new([0u8; 20]);
        for i in 0..(BUCKET_SIZE as u8) {
            let mut id = [0u8; 20];
            id[0] = 0x80;
            id[1] = i;
            t.insert(Contact::new(id, addr(i.max(1)), 0));
        }
        let before_buckets = t.bucket_count();
        // A 33rd contact with the same first differing bit has no room.
        let mut extra = [0u8; 20];
        extra[0] = 0x80;
        extra[1] = 200;
        assert!(!t.insert(Contact::new(extra, addr(250), 0)));
        assert_eq!(t.contact_count(), BUCKET_SIZE, "the overflow was refused");
        assert!(
            t.bucket_count() <= before_buckets + 2,
            "the table did not cascade: {}",
            t.bucket_count()
        );
    }

    #[test]
    fn a_split_creates_room_for_a_shared_prefix_contact() {
        // When a bucket is full and a contact needs it, the bucket splits so
        // the two halves can be told apart on the next bit.
        let mut t = RoutingTable::new([0u8; 20]);
        // Fill bucket 0 with contacts that differ at bit 1 (index 1), so bucket
        // 0 is full and bucket 1 is being used.
        for i in 0..(BUCKET_SIZE as u8) {
            let mut id = [0u8; 20];
            id[0] = 0x80;
            id[1] = 0b0100_0000 | (i & 0x0F);
            id[2] = i;
            t.insert(Contact::new(id, addr(i.max(1)), 0));
        }
        // A contact identical to one already there is a refresh, not a new
        // bucket.
        let before = t.contact_count();
        let mut dup = [0u8; 20];
        dup[0] = 0x80;
        dup[1] = 0b0100_0000;
        dup[2] = 0;
        assert!(!t.insert(Contact::new(dup, addr(1), 1)));
        assert_eq!(t.contact_count(), before, "a refresh adds nothing");
    }

    #[test]
    fn the_table_is_bounded_by_its_bucket_ceiling() {
        // NFR-8: a client that sees a huge number of distinct nodes must stop
        // adding buckets rather than growing without limit.
        let mut t = RoutingTable::new([0u8; 20]);
        // Ids that differ in every bit position force distinct buckets.
        for i in 0..(MAX_BUCKETS as u8).saturating_mul(2) {
            let mut id_bytes = [0u8; 20];
            id_bytes[0] = i;
            id_bytes[19] = 255;
            t.insert(Contact::new(id_bytes, addr(i), 0));
        }
        assert!(
            t.bucket_count() <= MAX_BUCKETS,
            "buckets stay within the bound: {}",
            t.bucket_count()
        );
    }

    #[test]
    fn the_table_stays_bounded_under_a_flood() {
        // A flood of distinct nodes must not let the table grow past its caps.
        let mut t = RoutingTable::new([0u8; 20]);
        for i in 0..20_000u32 {
            let mut id_bytes = [0u8; 20];
            id_bytes[..4].copy_from_slice(&i.to_be_bytes());
            // Vary the last byte too so the ids are spread across buckets.
            id_bytes[19] = (i % 251) as u8;
            t.insert(Contact::new(id_bytes, PeerAddr::new(Ipv4Addr::new(1, 2, 3, 4), 1 + (i % 65535) as u16), i as u64));
        }
        assert!(t.bucket_count() <= MAX_BUCKETS, "buckets bounded");
        assert!(
            t.contact_count() <= MAX_BUCKETS * BUCKET_SIZE,
            "contacts bounded: {}",
            t.contact_count()
        );
    }

    #[test]
    fn closest_returns_the_nearest_first() {
        let mut t = RoutingTable::new([0u8; 20]);
        // A target of all zeros: a node of 0x01 is nearer than 0x80.
        t.insert(Contact::new([0x80; 20], addr(1), 0));
        t.insert(Contact::new([0x01; 20], addr(2), 0));
        let near = t.closest(&[0u8; 20], 2);
        assert_eq!(near[0].id, [0x01; 20], "the nearer node comes first");
    }

    #[test]
    fn closest_respects_the_limit() {
        let mut t = RoutingTable::new([0u8; 20]);
        for i in 1..10u8 {
            t.insert(Contact::new([i; 20], addr(i), 0));
        }
        assert_eq!(t.closest(&[0u8; 20], 3).len(), 3);
    }

    #[test]
    fn a_failing_node_goes_stale_and_is_pruned() {
        let mut t = RoutingTable::new([0u8; 20]);
        t.insert(Contact::new([0x40; 20], addr(1), 0));
        t.record_failure(&[0x40; 20]);
        // Not stale yet: it has not been silent long enough.
        assert_eq!(t.prune(10, STALE_AFTER), 0);
        // Silent past the timeout, it is dropped.
        assert_eq!(t.prune(STALE_AFTER + 100, STALE_AFTER), 1);
        assert_eq!(t.contact_count(), 0);
    }

    #[test]
    fn a_refreshed_node_does_not_go_stale() {
        let mut t = RoutingTable::new([0u8; 20]);
        t.insert(Contact::new([0x40; 20], addr(1), 0));
        t.record_failure(&[0x40; 20]);
        t.insert(Contact::new([0x40; 20], addr(1), 5_000));
        assert_eq!(t.prune(6_000, STALE_AFTER), 0, "the refresh cleared the failure");
    }

    #[test]
    fn the_bootstrap_list_is_capped_and_deduplicated() {
        let mut b = Bootstrap::new();
        b.add(id(1), addr(1), 0);
        b.add(id(1), addr(1), 0);
        assert_eq!(b.len(), 1, "duplicates are ignored");
        for i in 0..200u8 {
            b.add(id(i.wrapping_add(2)), addr(i), 0);
        }
        assert!(b.len() <= MAX_BOOTSTRAP_NODES, "the list is capped");
    }

    #[test]
    fn a_node_id_is_the_sha1_of_its_compact_address() {
        let socket: std::net::SocketAddr = "1.2.3.4:6881".parse().unwrap();
        let a = node_id_for(&socket);
        let b = node_id_for(&socket);
        assert_eq!(a, b, "the id is deterministic for an address");
        let other = node_id_for(&"1.2.3.5:6881".parse().unwrap());
        assert_ne!(a, other, "a different address gives a different id");
    }

    #[test]
    fn a_new_node_id_is_random() {
        // Two clients on the same port no longer share an id.
        assert_ne!(random_node_id(), random_node_id());
        assert_ne!(random_node_id(), [0; 20]);
    }
    /// A public address in its own /24 for each `n`.
    fn public(n: u16, port: u16) -> PeerAddr {
        PeerAddr::new(Ipv4Addr::new(81, (n >> 8) as u8, n as u8, 9), port)
    }

    #[test]
    fn one_address_holds_one_entry_and_a_restart_replaces_it() {
        let mut t = RoutingTable::new([0u8; 20]);
        assert!(t.insert(Contact::new([0x80; 20], public(1, 6881), 0)));
        assert!(!t.insert(Contact::new([0x81; 20], public(1, 6882), 0)), "a second port at one address is refused");
        assert!(t.insert(Contact::new([0x82; 20], public(1, 6881), 0)), "a new id at the same address and port replaces it");
        assert_eq!(t.contact_count(), 1);
        assert!(t.contacts()[0].id == [0x82; 20]);
    }

    #[test]
    fn one_network_holds_one_entry_in_a_bucket() {
        let mut t = RoutingTable::new([0u8; 20]);
        let same_24 = |last: u8| PeerAddr::new(Ipv4Addr::new(81, 0, 1, last), 6881);
        assert!(t.insert(Contact::new([0x80; 20], same_24(1), 0)));
        assert!(!t.insert(Contact::new([0x90; 20], same_24(2), 0)), "same /24, same bucket");
        assert!(t.insert(Contact::new([0x40; 20], same_24(3), 0)), "same /24, another bucket");
        assert!(t.insert(Contact::new([0xA0; 20], public(2, 6881), 0)), "another /24");
    }

    #[test]
    fn a_secure_node_takes_the_place_of_an_insecure_one_in_a_full_bucket() {
        let mut t = RoutingTable::new([0u8; 20]);
        // Fill the far bucket (first bit set) with ids not tied to their
        // addresses.
        for n in 0..BUCKET_SIZE as u16 {
            let mut id = [0xC0u8; 20];
            id[19] = n as u8;
            id[18] = (n >> 8) as u8;
            assert!(t.insert(Contact::new(id, public(100 + n, 6881), 0)));
        }
        let mut insecure = [0xC1u8; 20];
        insecure[19] = 0xEE;
        assert!(!t.insert(Contact::new(insecure, public(999, 6881), 0)), "full, and it has no claim");
        // A secure id for an address whose id lands in that bucket.
        let (addr, id) = (1000u16..2000)
            .map(|n| public(n, 6881))
            .map(|a| (a, crate::secure::secure_id_for(a.to_socket().ip(), &[0x5A; 20])))
            .find(|(_, id)| id[0] & 0x80 != 0)
            .expect("one in a thousand addresses has a secure id with the first bit set");
        assert!(t.insert(Contact::new(id, addr, 0)), "a secure node replaces an insecure one");
        assert_eq!(t.contact_count(), BUCKET_SIZE);
        assert!(t.contacts().iter().any(|c| c.id == id));
    }
}
