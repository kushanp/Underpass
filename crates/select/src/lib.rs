//! Rarest-first block selection with an endgame phase (D-3, FR-26).
//!
//! Availability is estimated from a fixed-size ring of recent piece sightings
//! rather than exact per-piece counters, so the memory it costs is bounded by
//! the reservoir size and not by the torrent's piece count (§5.2, NFR-8). A
//! per-piece tally of the samples in the ring makes each lookup O(1); scanning
//! the ring per lookup, as this once did, made a single request cost
//! pieces x samples and stalled the engine for seconds (NFR-9).
//!
//! Selection prefers pieces already started, so the number of half-assembled
//! pieces (each one a budget reservation) stays small, then the rarest fresh
//! piece. The endgame phase, in which a block may be asked of several peers,
//! begins only once every block of every missing piece is requested or held.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

pub mod priority;
pub mod strategy;

pub use priority::{
    file_progress, ByFileLength, FileLayout, FileProgress, NoPreference, PiecePriority, Precomputed,
    Priority,
};
pub use strategy::{PieceStrategy, PieceView, StrategyFactory, TorrentLayout};

/// Bound on the availability reservoir per torrent (§5.2).
pub const RESERVOIR_CAPACITY: usize = 10_000;

/// The protocol caps a request message's block list; the scheduler keeps at
/// most this many requests outstanding per peer.
pub const MAX_REQUESTS_PER_PEER: u32 = 250;
/// Default pipeline depth per peer. Sixteen 16 KiB blocks keeps a connection
/// busy across a 100 ms round trip at about 2.5 MB/s; four capped every peer
/// at a quarter of that however fast it was.
pub const DEFAULT_REQUESTS_PER_PEER: u32 = 16;
/// The most peers one block is asked of during the endgame.
const MAX_ENDGAME_DUPLICATES: usize = 2;

/// One piece-sighting sample: peer `peer` holds piece `piece`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub piece: u32,
    pub peer: u32,
}

/// A fixed-capacity ring of recent piece sightings (NFR-8).
#[derive(Debug, Clone)]
pub struct Reservoir {
    buf: VecDeque<Sample>,
    capacity: usize,
    /// Samples per piece currently in the ring. Holds at most `capacity`
    /// entries, so the bound is unchanged.
    counts: HashMap<u32, u32>,
}

impl Reservoir {
    pub fn new() -> Self {
        Self::with_capacity(RESERVOIR_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(1024)),
            capacity: capacity.max(1),
            counts: HashMap::new(),
        }
    }

    /// Record that `peer` holds `piece`. When the ring is full the oldest
    /// sample is evicted, so the reservoir never grows past its bound.
    pub fn record(&mut self, piece: u32, peer: u32) {
        if self.buf.len() == self.capacity {
            if let Some(old) = self.buf.pop_front() {
                self.uncount(old.piece);
            }
        }
        self.buf.push_back(Sample { piece, peer });
        *self.counts.entry(piece).or_insert(0) += 1;
    }

    fn uncount(&mut self, piece: u32) {
        if let Some(n) = self.counts.get_mut(&piece) {
            *n -= 1;
            if *n == 0 {
                self.counts.remove(&piece);
            }
        }
    }

    /// Remove a peer's samples, called when a peer disconnects.
    pub fn remove_peer(&mut self, peer: u32) {
        let mut gone = Vec::new();
        self.buf.retain(|s| {
            if s.peer == peer {
                gone.push(s.piece);
                false
            } else {
                true
            }
        });
        for piece in gone {
            self.uncount(piece);
        }
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.counts.clear();
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of samples referencing `piece`: its estimated availability.
    /// A piece nobody has reported scores 0, which is the rarest and therefore
    /// highest priority, so requesting it is always safe.
    pub fn availability(&self, piece: u32) -> u32 {
        self.counts.get(&piece).copied().unwrap_or(0)
    }
}

impl Default for Reservoir {
    fn default() -> Self {
        Self::new()
    }
}

/// A block request: which peer, which piece, and where within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRequest {
    pub peer: u32,
    pub piece: u32,
    pub begin: u32,
    pub length: u32,
}

/// What the scheduler decided to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Issue this block request.
    Request(BlockRequest),
    /// Nothing to request from this peer right now.
    Idle,
}

/// Per-peer scheduling state, indexed by a dense peer id. Choke and interest
/// live in the peer layer, which is the single source of truth; this struct
/// holds only what piece selection needs.
#[derive(Debug, Clone, Default)]
struct PeerSlot {
    /// Peer's piece bitmap.
    bitfield: Vec<u8>,
    /// Blocks asked of this peer and not yet delivered or cancelled.
    outstanding: u32,
    /// How fast the peer delivers, for speed classes.
    speed: SpeedClass,
    /// Pieces the peer suggested (BEP 6), newest last; at most
    /// `MAX_SUGGESTIONS`.
    suggested: Vec<u32>,
}

/// The most suggestions kept per peer; older ones are forgotten.
pub const MAX_SUGGESTIONS: usize = 16;

/// How fast a peer delivers, judged by how long it would take to fetch a
/// whole piece alone. Pieces started by one class are left to that class,
/// so a slow peer cannot hold up a piece a fast one could finish.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpeedClass {
    /// Over [`SLOW_PIECE_SECS`] a piece, or not measured yet.
    #[default]
    Slow,
    Medium,
    /// [`FAST_PIECE_SECS`] a piece or less.
    Fast,
}

/// A peer that fetches a piece in this many seconds or less is fast.
pub const FAST_PIECE_SECS: f64 = 5.0;
/// A peer that needs longer than this for a piece is slow.
pub const SLOW_PIECE_SECS: f64 = 30.0;

/// A piece whose deadline is this close, or past, is urgent: its blocks may
/// also be asked of a second peer that is not slow.
pub const URGENT: Duration = Duration::from_secs(2);
/// The gap between the deadlines of successive pieces in the streaming
/// read-ahead window: the first is due this soon, the next twice as late.
pub const STREAM_STEP: Duration = Duration::from_secs(1);

impl SpeedClass {
    /// The class of a peer delivering `rate` bytes a second, for pieces of
    /// `piece_length` bytes.
    pub fn of(rate: f64, piece_length: u32) -> Self {
        if rate <= 0.0 {
            return Self::Slow;
        }
        let secs = f64::from(piece_length) / rate;
        if secs <= FAST_PIECE_SECS {
            Self::Fast
        } else if secs <= SLOW_PIECE_SECS {
            Self::Medium
        } else {
            Self::Slow
        }
    }
}

/// Rarest-first block scheduler for one torrent.
///
/// `P` is the file-priority rule (FR-12). It is a type parameter rather than a
/// boxed trait object so the selector stays `Clone` and `Debug`, both of which
/// the engine relies on. `Selector::new` yields `NoPreference`, which is inert,
/// so behaviour is unchanged until a rule is installed.
#[derive(Debug, Clone)]
pub struct Selector<P = NoPreference> {
    piece_count: u32,
    piece_length: u32,
    /// The torrent's length, which is what makes the last piece short.
    total_length: u64,
    block_size: u32,
    /// Pieces already held and verified.
    have: Vec<bool>,
    have_count: u32,
    /// An empty mask means the entire torrent is wanted.
    wanted: Vec<bool>,
    wanted_count: u32,
    missing_wanted: u32,
    /// Outstanding requests: which peers each block was asked of. A block has
    /// more than one peer only during the endgame. Bounded by peers x depth.
    requests: HashMap<(u32, u32), Vec<u32>>,
    /// Distinct requested blocks per piece.
    requested_blocks: HashMap<u32, u32>,
    /// Requests outstanding, duplicates included.
    in_flight: usize,
    /// Blocks already received for a piece but not yet verified, as a set of
    /// block offsets per piece. Cleared when the piece completes or is
    /// invalidated (NFR-23).
    received: BTreeMap<u32, BTreeSet<u32>>,
    /// Missing pieces with at least one block requested or received.
    partial: BTreeSet<u32>,
    /// Blocks of missing pieces neither requested nor received. Zero means
    /// every remaining block is spoken for, which is when the endgame starts.
    free_blocks: u64,
    peers: Vec<PeerSlot>,
    reservoir: Reservoir,
    max_requests_per_peer: u32,
    /// The endgame forced on by the caller, regardless of progress (D-3).
    endgame_forced: bool,
    /// Endgame duplicates made redundant by a delivery, as (peer, piece,
    /// begin), for the engine to send `cancel` for. Bounded by in-flight.
    cancels: Vec<(u32, u32, u32)>,
    /// The most pieces that may be in progress at once. A fresh piece is not
    /// started past it, because each one needs a piece buffer when its first
    /// block lands, and a buffer the budget refuses means a dropped block.
    max_open_pieces: usize,
    /// How badly each piece is wanted, when the user has expressed a preference
    /// (FR-12). `NoPreference` by default, so selection is rarity-only unless a
    /// rule is installed.
    priority: P,
    /// Exact availability, one counter per piece, when switched on; the
    /// reservoir's estimate otherwise.
    exact: Option<Vec<u16>>,
    /// The random options (PLAN-picking.md).
    options: PickOptions,
    /// For speed classes: the class of the peer that started each piece in
    /// `partial`. Bounded by the open pieces.
    piece_class: HashMap<u32, SpeedClass>,
    /// Pieces shorter than the piece length other than the last: in a
    /// v2-only torrent the last piece of each file (BEP 52).
    short: BTreeMap<u32, u32>,
    /// Pieces wanted by a time, set by the caller (a player, over RPC).
    deadlines: BTreeMap<u32, Instant>,
    /// Streaming: how many pieces past the first missing one get deadlines,
    /// and those deadlines, rebuilt by `refresh_stream`.
    stream: Option<u32>,
    stream_deadlines: BTreeMap<u32, Instant>,
    /// Every wanted piece before this is held: where the stream window
    /// starts looking.
    stream_cursor: u32,
}

/// How the selector uses randomness when picking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickOptions {
    /// While fewer than this many pieces are held, availability is ignored
    /// and pieces are taken at random, so there is soon something to upload.
    pub random_first: u32,
    /// Break ties between equally good pieces at random, not by index.
    pub random_ties: bool,
    /// The per-torrent seed the random order is drawn from.
    pub seed: u64,
    /// Leave a started piece to peers of the class that started it.
    pub speed_classes: bool,
}

impl Default for PickOptions {
    /// Off: the deterministic order this selector always had.
    fn default() -> Self {
        Self {
            random_first: 0,
            random_ties: false,
            seed: 0,
            speed_classes: false,
        }
    }
}

impl PickOptions {
    /// A seed that differs from run to run and torrent to torrent.
    pub fn fresh_seed() -> u64 {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(0x5eed);
        h.finish()
    }
}

/// A well-mixed 64-bit value for `piece` under `seed` (SplitMix64), which
/// gives every torrent its own fixed random order of pieces.
fn mix(seed: u64, piece: u32) -> u64 {
    let mut z = seed.wrapping_add(u64::from(piece).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A selector with no file preference, which is what the client uses today.
pub type DefaultSelector = Selector<NoPreference>;

impl Selector<NoPreference> {
    /// Build an inert selector: no file preference, so selection is rarity-only.
    ///
    /// Every piece is taken to be `piece_length` long until
    /// [`with_total_length`](Selector::with_total_length) says otherwise.
    pub fn new(piece_count: u32, piece_length: u32) -> Selector<NoPreference> {
        let mut s = Selector {
            piece_count,
            piece_length,
            total_length: u64::from(piece_count) * u64::from(piece_length),
            block_size: 16 * 1024,
            have: vec![false; piece_count as usize],
            have_count: 0,
            wanted: Vec::new(),
            wanted_count: piece_count,
            missing_wanted: piece_count,
            requests: HashMap::new(),
            requested_blocks: HashMap::new(),
            in_flight: 0,
            received: BTreeMap::new(),
            partial: BTreeSet::new(),
            free_blocks: 0,
            peers: Vec::new(),
            reservoir: Reservoir::new(),
            max_requests_per_peer: DEFAULT_REQUESTS_PER_PEER,
            endgame_forced: false,
            cancels: Vec::new(),
            max_open_pieces: usize::MAX,
            // `NoPreference` is inert, so this is the shipped behaviour.
            priority: NoPreference,
            exact: None,
            options: PickOptions::default(),
            piece_class: HashMap::new(),
            short: BTreeMap::new(),
            deadlines: BTreeMap::new(),
            stream: None,
            stream_deadlines: BTreeMap::new(),
            stream_cursor: 0,
        };
        s.recount();
        s
    }
}

/// Everything that does not depend on the rule, so it is written once for any
/// `P` rather than duplicated.
impl<P: PiecePriority> Selector<P> {
    /// Re-seat the rule onto a different type, for a caller that built the
    /// selector inert and only then learned the torrent's rule.
    ///
    /// Every other field moves across unchanged, so installing a rule cannot
    /// disturb the peer bitfields or the in-flight set it has already built up.
    pub fn with_priority<Q: PiecePriority>(self, priority: Q) -> Selector<Q> {
        Selector {
            piece_count: self.piece_count,
            piece_length: self.piece_length,
            total_length: self.total_length,
            block_size: self.block_size,
            have: self.have,
            have_count: self.have_count,
            wanted: self.wanted,
            wanted_count: self.wanted_count,
            missing_wanted: self.missing_wanted,
            requests: self.requests,
            requested_blocks: self.requested_blocks,
            in_flight: self.in_flight,
            received: self.received,
            partial: self.partial,
            free_blocks: self.free_blocks,
            peers: self.peers,
            reservoir: self.reservoir,
            max_requests_per_peer: self.max_requests_per_peer,
            endgame_forced: self.endgame_forced,
            cancels: self.cancels,
            max_open_pieces: self.max_open_pieces,
            priority,
            exact: self.exact,
            options: self.options,
            piece_class: self.piece_class,
            short: self.short,
            deadlines: self.deadlines,
            stream: self.stream,
            stream_deadlines: self.stream_deadlines,
            stream_cursor: self.stream_cursor,
        }
    }

    /// The rule in force, for a selector that has one.
    pub fn set_priority(&mut self, rule: P) { self.priority = rule; }

    pub fn priority_rule(&self) -> &P {
        &self.priority
    }

    pub fn priority_rule_mut(&mut self) -> &mut P {
        &mut self.priority
    }

    /// Set the random options; they apply from the next request.
    pub fn set_pick_options(&mut self, options: PickOptions) {
        self.options = options;
    }

    pub fn pick_options(&self) -> PickOptions {
        self.options
    }

    /// Count availability exactly (one counter per piece, rebuilt from every
    /// peer's bitfield now) or go back to the reservoir's estimate.
    pub fn set_exact_availability(&mut self, on: bool) {
        if !on {
            self.exact = None;
            return;
        }
        if self.exact.is_some() {
            return;
        }
        let mut counts = vec![0u16; self.piece_count as usize];
        for slot in &self.peers {
            for (piece, n) in counts.iter_mut().enumerate() {
                if bitfield_has(&slot.bitfield, self.piece_count, piece as u32) {
                    *n = n.saturating_add(1);
                }
            }
        }
        self.exact = Some(counts);
    }

    /// Record how fast `peer` delivers, in bytes a second, for speed
    /// classes.
    pub fn set_peer_rate(&mut self, peer: u32, rate: f64) {
        let class = SpeedClass::of(rate, self.piece_length);
        if let Some(slot) = self.peers.get_mut(peer as usize) {
            slot.speed = class;
        }
    }

    /// `peer` suggests `piece` (BEP 6): asking it for that piece is cheap
    /// for it, so the piece is boosted for that peer.
    pub fn suggest(&mut self, peer: u32, piece: u32) {
        if piece >= self.piece_count || self.has_piece(piece) {
            return;
        }
        if let Some(slot) = self.peers.get_mut(peer as usize) {
            if !slot.suggested.contains(&piece) {
                if slot.suggested.len() >= MAX_SUGGESTIONS {
                    slot.suggested.remove(0);
                }
                slot.suggested.push(piece);
            }
        }
    }

    /// Pick among `pieces` only: the rarest that `peer` holds with an
    /// unrequested block. For a peer that chokes us but lets us fetch these
    /// pieces anyway (BEP 6 allowed fast).
    pub fn next_request_in(&mut self, peer: u32, pieces: &[u32]) -> Action {
        if !self.peer_may_send(peer) || self.outstanding_for(peer) >= self.max_requests_per_peer {
            return Action::Idle;
        }
        let best = pieces
            .iter()
            .copied()
            .filter(|&p| {
                p < self.piece_count
                    && !self.has_piece(p)
                    && self.is_wanted(p)
                    && self.peer_has_piece(peer, p)
                    && self.piece_free(p) > 0
            })
            .min_by_key(|&p| (self.availability(p), p));
        match best.and_then(|p| Some((p, self.first_free_block(p)?))) {
            Some((piece, begin)) => self.issue(peer, piece, begin),
            None => Action::Idle,
        }
    }

    /// The class `peer` was last put in.
    pub fn peer_speed(&self, peer: u32) -> SpeedClass {
        self.peers.get(peer as usize).map_or(SpeedClass::Slow, |s| s.speed)
    }

    /// Want `piece` by `deadline`, or no longer (`None`). A piece held
    /// already, or past the end, is ignored.
    pub fn set_piece_deadline(&mut self, piece: u32, deadline: Option<Instant>) {
        match deadline {
            Some(at) if piece < self.piece_count && !self.has_piece(piece) => {
                self.deadlines.insert(piece, at);
            }
            _ => {
                self.deadlines.remove(&piece);
            }
        }
    }

    pub fn clear_deadlines(&mut self) {
        self.deadlines.clear();
    }

    /// Stream: keep deadlines on the `read_ahead` wanted pieces from the
    /// first missing one (the playback position), or stop (`None`).
    pub fn set_stream(&mut self, read_ahead: Option<u32>) {
        self.stream = read_ahead.filter(|n| *n > 0);
        if self.stream.is_none() {
            self.stream_deadlines.clear();
        }
    }

    pub fn streaming(&self) -> Option<u32> {
        self.stream
    }

    /// Move the stream window to the first missing wanted piece and give
    /// its pieces deadlines from `now`, one `STREAM_STEP` apart.
    pub fn refresh_stream(&mut self, now: Instant) {
        self.stream_deadlines.clear();
        let Some(read_ahead) = self.stream else {
            return;
        };
        while self.stream_cursor < self.piece_count
            && (self.has_piece(self.stream_cursor) || !self.is_wanted(self.stream_cursor))
        {
            self.stream_cursor += 1;
        }
        let mut due = now;
        let mut piece = self.stream_cursor;
        let mut placed = 0;
        while placed < read_ahead && piece < self.piece_count {
            if !self.has_piece(piece) && self.is_wanted(piece) {
                due += STREAM_STEP;
                self.stream_deadlines.insert(piece, due);
                placed += 1;
            }
            piece += 1;
        }
    }

    /// When `piece` is wanted by, from either a set deadline or the stream.
    pub fn deadline(&self, piece: u32) -> Option<Instant> {
        match (self.deadlines.get(&piece), self.stream_deadlines.get(&piece)) {
            (Some(a), Some(b)) => Some(*a.min(b)),
            (a, b) => a.or(b).copied(),
        }
    }

    /// Pieces with a deadline, each once.
    fn deadline_pieces(&self) -> impl Iterator<Item = u32> + '_ {
        let set = self.deadlines.keys();
        let stream = self.stream_deadlines.keys().filter(|p| !self.deadlines.contains_key(p));
        set.chain(stream).copied()
    }

    /// The most pressing piece with a deadline that `peer` holds and that
    /// has a block nobody was asked for: the earliest deadline, then the
    /// rarest. Deadlines go past the open-piece cap, because a late piece is
    /// worse than one more buffer.
    fn deadline_piece_for(&self, peer: u32) -> Option<u32> {
        self.deadline_pieces()
            .filter(|&piece| {
                self.is_wanted(piece) && self.peer_has_piece(peer, piece) && self.piece_free(piece) > 0
            })
            .filter_map(|piece| Some((self.deadline(piece)?, self.availability(piece), piece)))
            .min()
            .map(|(_, _, piece)| piece)
    }

    /// For a peer that is not slow: a block of an urgent piece that is on
    /// order from someone else, so the faster answer wins (time-critical
    /// pieces). Asked of at most two peers at once, like the endgame.
    fn urgent_duplicate_for(&self, peer: u32, now: Instant) -> Option<(u32, u32)> {
        if self.peer_speed(peer) == SpeedClass::Slow {
            return None;
        }
        let mut best = None;
        for piece in self.deadline_pieces() {
            let Some(due) = self.deadline(piece) else { continue };
            if due.saturating_duration_since(now) > URGENT || !self.peer_has_piece(peer, piece) {
                continue;
            }
            let received = self.received.get(&piece);
            for b in 0..self.blocks_of(piece) {
                let begin = b * self.block_size;
                if received.is_some_and(|s| s.contains(&begin)) {
                    continue;
                }
                let Some(askers) = self.requests.get(&(piece, begin)) else { continue };
                if askers.contains(&peer) || askers.len() >= MAX_ENDGAME_DUPLICATES {
                    continue;
                }
                let key = (due, askers.len(), piece, begin);
                if best.is_none_or(|b| key < b) {
                    best = Some(key);
                }
            }
        }
        best.map(|(_, _, piece, begin)| (piece, begin))
    }

    pub fn exact_availability(&self) -> bool {
        self.exact.is_some()
    }

    /// How many peers hold `piece`: exact when that is switched on, else the
    /// reservoir's estimate.
    pub fn availability(&self, piece: u32) -> u32 {
        match &self.exact {
            Some(counts) => counts.get(piece as usize).map_or(0, |n| u32::from(*n)),
            None => self.reservoir.availability(piece),
        }
    }

    /// Add one to (or take one from) the exact count of every piece in `bits`.
    fn count_bitfield(&mut self, bits: &[u8], add: bool) {
        let piece_count = self.piece_count;
        if let Some(counts) = self.exact.as_mut() {
            for (piece, n) in counts.iter_mut().enumerate() {
                if bitfield_has(bits, piece_count, piece as u32) {
                    *n = if add { n.saturating_add(1) } else { n.saturating_sub(1) };
                }
            }
        }
    }

    /// Change the download selection before any requests are in flight.
    pub fn set_wanted(&mut self, wanted: Vec<bool>) {
        self.wanted = wanted;
        self.stream_cursor = 0;
        self.recount();
    }

    pub fn is_wanted(&self, piece: u32) -> bool {
        self.wanted.get(piece as usize).copied().unwrap_or(true)
    }

    pub fn wanted_progress(&self) -> (u32, u32) {
        (self.wanted_count - self.missing_wanted, self.wanted_count)
    }

    pub fn with_block_size(mut self, block_size: u32) -> Self {
        self.block_size = block_size.max(1);
        self.recount();
        self
    }

    /// Give the torrent's real length, so the last piece is requested at its
    /// real size. Without it the final piece was asked for at full length,
    /// which no peer can serve, so a torrent never finished.
    pub fn with_total_length(mut self, total_length: u64) -> Self {
        let max = u64::from(self.piece_count) * u64::from(self.piece_length);
        self.total_length = total_length.min(max);
        self.recount();
        self
    }

    /// Give the sizes of pieces that are short though not last, so each is
    /// requested at its real size.
    pub fn with_short_pieces(mut self, short: impl IntoIterator<Item = (u32, u32)>) -> Self {
        self.short = short.into_iter().filter(|&(i, _)| i < self.piece_count).collect();
        self.recount();
        self
    }

    pub fn with_pipeline_depth(mut self, depth: u32) -> Self {
        self.max_requests_per_peer = depth.clamp(1, MAX_REQUESTS_PER_PEER);
        self
    }

    pub fn piece_count(&self) -> u32 {
        self.piece_count
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn reservoir(&self) -> &Reservoir {
        &self.reservoir
    }

    /// Byte length of piece `index`: the piece length, except for a short
    /// final piece.
    pub fn piece_size(&self, index: u32) -> u32 {
        self.piece_size_within(index, self.total_length)
    }

    /// Byte length of piece `index`, given the torrent's total length.
    ///
    /// This is the piece map's view, where one cell per piece has to show how
    /// many blocks that piece really has.
    pub fn piece_size_within(&self, index: u32, total_length: u64) -> u32 {
        let length = u64::from(self.piece_length);
        if length == 0 || index as u64 >= self.piece_count as u64 {
            return 0;
        }
        if let Some(&size) = self.short.get(&index) {
            return size;
        }
        let start = index as u64 * length;
        let remaining = total_length.saturating_sub(start);
        if remaining == 0 {
            return 0;
        }
        remaining.min(length) as u32
    }

    /// Number of blocks in a piece of `size` bytes.
    pub fn blocks_in(&self, size: u32) -> u32 {
        size.div_ceil(self.block_size)
    }

    fn blocks_of(&self, piece: u32) -> u32 {
        self.blocks_in(self.piece_size(piece))
    }

    // ---- derived bookkeeping ----------------------------------------------

    /// Blocks of `piece` neither requested nor received; zero for a held piece.
    fn piece_free(&self, piece: u32) -> u64 {
        if self.has_piece(piece) || !self.is_wanted(piece) {
            return 0;
        }
        let received = self.received.get(&piece).map_or(0, |b| b.len() as u32);
        let requested = self.requested_blocks.get(&piece).copied().unwrap_or(0);
        u64::from(self.blocks_of(piece).saturating_sub(received + requested))
    }

    /// Re-derive `free_blocks` and the partial set for one piece after its
    /// state changed. `before` is what [`piece_free`](Self::piece_free)
    /// returned before the change.
    fn settle(&mut self, piece: u32, before: u64) {
        let after = self.piece_free(piece);
        self.free_blocks = (self.free_blocks + after).saturating_sub(before);
        let started = self.is_wanted(piece) && !self.has_piece(piece)
            && (self.received.get(&piece).is_some_and(|b| !b.is_empty())
                || self.requested_blocks.contains_key(&piece));
        if started {
            self.partial.insert(piece);
        } else {
            self.partial.remove(&piece);
            self.piece_class.remove(&piece);
        }
    }

    /// Rebuild every derived count from the primary state. O(pieces), so only
    /// for configuration changes and the rare bulk reset.
    fn recount(&mut self) {
        self.have_count = self.have.iter().filter(|h| **h).count() as u32;
        self.wanted_count = 0;
        self.missing_wanted = 0;
        for piece in 0..self.piece_count {
            if self.is_wanted(piece) {
                self.wanted_count += 1;
                self.missing_wanted += u32::from(!self.has_piece(piece));
            }
        }
        self.requested_blocks.clear();
        self.in_flight = 0;
        for slot in &mut self.peers {
            slot.outstanding = 0;
        }
        for ((piece, _), peers) in &self.requests {
            *self.requested_blocks.entry(*piece).or_insert(0) += 1;
            self.in_flight += peers.len();
            for p in peers {
                if let Some(slot) = self.peers.get_mut(*p as usize) {
                    slot.outstanding += 1;
                }
            }
        }
        self.partial.clear();
        self.free_blocks = 0;
        for piece in 0..self.piece_count {
            self.settle(piece, 0);
        }
    }

    /// Withdraw the request for one block from `only` (or from everyone).
    fn drop_request(&mut self, piece: u32, begin: u32, only: Option<u32>) {
        let key = (piece, begin);
        let Some(peers) = self.requests.get_mut(&key) else {
            return;
        };
        let mut removed = Vec::new();
        peers.retain(|p| {
            if only.is_none_or(|o| o == *p) {
                removed.push(*p);
                false
            } else {
                true
            }
        });
        let emptied = peers.is_empty();
        for p in removed {
            self.in_flight -= 1;
            if let Some(slot) = self.peers.get_mut(p as usize) {
                slot.outstanding = slot.outstanding.saturating_sub(1);
            }
        }
        if emptied {
            let before = self.piece_free(piece);
            self.requests.remove(&key);
            if let Some(n) = self.requested_blocks.get_mut(&piece) {
                *n -= 1;
                if *n == 0 {
                    self.requested_blocks.remove(&piece);
                }
            }
            self.settle(piece, before);
        }
    }

    /// Withdraw every request for a piece.
    fn drop_piece_requests(&mut self, piece: u32) {
        if !self.requested_blocks.contains_key(&piece) {
            return;
        }
        for b in 0..self.blocks_of(piece) {
            self.drop_request(piece, b * self.block_size, None);
        }
    }

    // ---- peers ------------------------------------------------------------

    /// Register a peer with its bitfield, giving it dense id `peer`.
    ///
    /// Choke and interest are not tracked here: the peer layer owns them, and
    /// duplicating that state is how the two layers drift apart.
    pub fn add_peer(&mut self, peer: u32, bitfield: Vec<u8>) {
        self.reserve_slot(peer);
        self.record_bitfield(peer, &bitfield);
        self.peers[peer as usize].bitfield = bitfield;
    }

    /// Remove a peer, dropping its samples and outstanding requests.
    pub fn remove_peer(&mut self, peer: u32) {
        self.reservoir.remove_peer(peer);
        if self.exact.is_some() {
            if let Some(bits) = self.peers.get(peer as usize).map(|s| s.bitfield.clone()) {
                self.count_bitfield(&bits, false);
            }
        }
        let mine: Vec<(u32, u32)> = self
            .requests
            .iter()
            .filter(|(_, peers)| peers.contains(&peer))
            .map(|(k, _)| *k)
            .collect();
        for (piece, begin) in mine {
            self.drop_request(piece, begin, Some(peer));
        }
        if let Some(slot) = self.peers.get_mut(peer as usize) {
            slot.bitfield.clear();
            slot.outstanding = 0;
        }
    }

    fn reserve_slot(&mut self, peer: u32) {
        while self.peers.len() <= peer as usize {
            self.peers.push(PeerSlot::default());
        }
    }

    /// Record a peer's current bitfield, replacing any earlier one.
    pub fn set_bitfield(&mut self, peer: u32, bits: Vec<u8>) {
        self.reserve_slot(peer);
        // Re-derive availability from the new bitfield, dropping this peer's
        // earlier contribution so counts are not inflated.
        self.record_bitfield(peer, &bits);
        self.peers[peer as usize].bitfield = bits;
    }

    /// Record that `peer` now holds `piece`, from a `have` message.
    ///
    /// One sample and one bit. Re-recording the whole bitfield per `have`, as
    /// [`set_bitfield`](Self::set_bitfield) does, cost a pass over every piece
    /// for each piece a peer finished.
    pub fn peer_got_piece(&mut self, peer: u32, piece: u32) {
        if piece >= self.piece_count {
            return;
        }
        self.reserve_slot(peer);
        if self.peer_has_piece(peer, piece) {
            return;
        }
        let bits = &mut self.peers[peer as usize].bitfield;
        let byte = (piece / 8) as usize;
        let needed = (self.piece_count as usize).div_ceil(8);
        if bits.len() < needed {
            bits.resize(needed, 0);
        }
        bits[byte] |= 0x80 >> (piece % 8);
        self.reservoir.record(piece, peer);
        if let Some(n) = self.exact.as_mut().and_then(|c| c.get_mut(piece as usize)) {
            *n = n.saturating_add(1);
        }
    }

    /// Re-record availability for a peer's whole bitfield.
    fn record_bitfield(&mut self, peer: u32, bits: &[u8]) {
        // Remove the peer's previous contribution first so availability does
        // not double-count across repeated bitfields.
        self.reservoir.remove_peer(peer);
        for piece in 0..self.piece_count {
            if bitfield_has(bits, self.piece_count, piece) {
                self.reservoir.record(piece, peer);
            }
        }
        if self.exact.is_some() {
            // The slot still holds the peer's earlier bitfield, if any.
            if let Some(old) = self.peers.get(peer as usize).map(|s| s.bitfield.clone()) {
                self.count_bitfield(&old, false);
            }
            self.count_bitfield(bits, true);
        }
    }

    // ---- our pieces ---------------------------------------------------------

    /// Mark a piece held and verified. Clears its in-flight and received
    /// bookkeeping.
    pub fn add_have(&mut self, piece: u32) {
        if piece >= self.piece_count {
            return;
        }
        self.drop_piece_requests(piece);
        let before = self.piece_free(piece);
        self.received.remove(&piece);
        if !self.have[piece as usize] {
            self.have[piece as usize] = true;
            self.have_count += 1;
            self.missing_wanted -= u32::from(self.is_wanted(piece));
        }
        self.settle(piece, before);
        self.deadlines.remove(&piece);
        self.stream_deadlines.remove(&piece);
        for slot in &mut self.peers {
            slot.suggested.retain(|p| *p != piece);
        }
        if self.is_complete() {
            self.endgame_forced = false;
        }
    }

    /// Mark a piece as still missing, so every one of its blocks is requested
    /// again. Used when a verified piece turns out to be unusable (NFR-23).
    pub fn remove_have(&mut self, piece: u32) {
        if piece >= self.piece_count {
            return;
        }
        let before = self.piece_free(piece);
        if self.have[piece as usize] {
            self.have[piece as usize] = false;
            self.have_count -= 1;
            self.missing_wanted += u32::from(self.is_wanted(piece));
        }
        self.stream_cursor = self.stream_cursor.min(piece);
        self.settle(piece, before);
        self.reset_piece_blocks(piece);
    }

    pub fn has_piece(&self, piece: u32) -> bool {
        self.have.get(piece as usize).copied().unwrap_or(false)
    }

    pub fn have_count(&self) -> u32 {
        self.have_count
    }

    /// Every piece's state, one entry per piece, for the UI's piece map.
    ///
    /// The slice is borrowed rather than copied because a large torrent has
    /// hundreds of thousands of pieces and the view model is republished at 4 Hz
    /// (FR-43).
    pub fn have_flags(&self) -> &[bool] {
        &self.have
    }

    /// How many blocks of `piece` have been delivered, as
    /// `(blocks_held, blocks_total)`, for the piece map's detail row.
    ///
    /// `total_length` is needed because the torrent's last piece is shorter than
    /// the rest, so counting it at the full piece length would report blocks
    /// that do not exist.
    pub fn piece_block_progress(&self, piece: u32, total_length: u64) -> (u32, u32) {
        if piece as usize >= self.have.len() || self.has_piece(piece) {
            return (0, 0);
        }
        let size = self.piece_size_within(piece, total_length);
        let total = self.blocks_in(size);
        let held = self.received.get(&piece).map_or(0, |b| b.len() as u32);
        (held.min(total), total)
    }

    /// The blocks delivered for `piece`, as their byte offsets, sorted, for the
    /// map's detail row.
    pub fn piece_block_offsets(&self, piece: u32) -> Vec<u32> {
        match self.received.get(&piece) {
            Some(blocks) => blocks.iter().copied().collect(),
            None => Vec::new(),
        }
    }

    pub fn is_complete(&self) -> bool {
        // A torrent with no pieces is not complete: reporting it as such
        // would stop a download before it starts.
        self.piece_count > 0 && self.missing_wanted == 0
    }

    /// Byte progress across all held pieces, for the UI.
    pub fn have_bytes(&self, total_length: u64) -> u64 {
        let full = u64::from(self.piece_length);
        let held = u64::from(self.have_count);
        if held == self.piece_count as u64 {
            total_length
        } else if !self.short.is_empty() {
            let shortfall: u64 = self
                .short
                .iter()
                .filter(|&(&i, _)| self.has_piece(i))
                .map(|(_, &size)| full - u64::from(size))
                .sum();
            held.saturating_mul(full).saturating_sub(shortfall).min(total_length)
        } else {
            held.saturating_mul(full).min(total_length)
        }
    }

    // ---- requests -----------------------------------------------------------

    /// Drop a single outstanding block request from every peer it was asked
    /// of, used when a peer chokes and its requests must go elsewhere.
    pub fn cancel_block(&mut self, piece: u32, begin: u32) {
        self.drop_request(piece, begin, None);
    }

    /// Drop the request for one block from one peer only. In the endgame the
    /// same block may also be on order from another peer, and that request
    /// stays.
    pub fn cancel_block_from(&mut self, peer: u32, piece: u32, begin: u32) {
        self.drop_request(piece, begin, Some(peer));
    }

    /// Record that a block arrived. The piece is *not* marked held here: the
    /// caller hashes first and calls `add_have` only on success (FR-7,
    /// NFR-23).
    ///
    /// Any other peer the block was also asked of, during the endgame, is
    /// queued for a `cancel` (see [`take_cancels`](Self::take_cancels)).
    pub fn block_delivered(&mut self, peer: u32, piece: u32, begin: u32) {
        if let Some(askers) = self.requests.get(&(piece, begin)) {
            for other in askers.iter().copied().filter(|p| *p != peer) {
                self.cancels.push((other, piece, begin));
            }
        }
        self.drop_request(piece, begin, None);
        if !self.has_piece(piece) {
            let before = self.piece_free(piece);
            self.received.entry(piece).or_default().insert(begin);
            self.settle(piece, before);
        }
    }

    /// Forget that a block was received, because the caller could not keep
    /// it (the piece buffer was refused, say). It becomes requestable again;
    /// left marked, the piece could never complete.
    pub fn block_lost(&mut self, piece: u32, begin: u32) {
        let before = self.piece_free(piece);
        if let Some(blocks) = self.received.get_mut(&piece) {
            blocks.remove(&begin);
            if blocks.is_empty() {
                self.received.remove(&piece);
            }
        }
        self.settle(piece, before);
    }

    /// Cap the pieces in progress at once; see `max_open_pieces`.
    pub fn set_max_open_pieces(&mut self, n: usize) {
        self.max_open_pieces = n.max(1);
    }

    /// Pieces with a block requested or received but not yet verified.
    pub fn open_pieces(&self) -> usize {
        self.partial.len()
    }

    /// Take the endgame requests a delivery made redundant, as
    /// `(peer, piece, begin)`, so the peers are told not to send them.
    pub fn take_cancels(&mut self) -> Vec<(u32, u32, u32)> {
        std::mem::take(&mut self.cancels)
    }

    /// Forget a piece's received blocks and requests, so it is fetched again
    /// in full. Used when a piece fails verification (NFR-23) or when a
    /// resumed session learns it does not actually hold the data.
    pub fn reset_piece_blocks(&mut self, piece: u32) {
        self.drop_piece_requests(piece);
        let before = self.piece_free(piece);
        self.received.remove(&piece);
        self.settle(piece, before);
    }

    /// Drop every outstanding request for a piece, e.g. after a hash failure
    /// (NFR-23).
    pub fn cancel_piece(&mut self, piece: u32) {
        self.drop_piece_requests(piece);
    }

    /// Requests outstanding, endgame duplicates included.
    pub fn in_flight_count(&self) -> usize {
        self.in_flight
    }

    /// Whether a block may be asked of more than one peer (D-3): every block
    /// of every missing piece is already requested or held, or the caller
    /// forced it.
    pub fn endgame_active(&self) -> bool {
        !self.is_complete() && (self.endgame_forced || self.free_blocks == 0)
    }

    /// Force the endgame phase on.
    pub fn enter_endgame(&mut self) {
        self.endgame_forced = true;
    }

    /// Leave a forced endgame and drop every outstanding request.
    pub fn exit_endgame(&mut self) {
        self.endgame_forced = false;
        self.requests.clear();
        self.recount();
    }

    /// Whether peer `peer` currently holds piece `piece`.
    pub fn peer_has_piece(&self, peer: u32, piece: u32) -> bool {
        self.peers
            .get(peer as usize)
            .map(|s| bitfield_has(&s.bitfield, self.piece_count, piece))
            .unwrap_or(false)
    }

    /// Whether the peer layer considers `peer` able to send right now.
    ///
    /// The selector does not track choke or interest: the peer layer owns
    /// that state and gates calls into this scheduler, so a registered peer
    /// is by definition one the peer layer will allow to send.
    pub fn peer_may_send(&self, peer: u32) -> bool {
        self.peers.get(peer as usize).is_some()
    }

    /// Blocks asked of `peer` and not yet answered.
    pub fn outstanding_for(&self, peer: u32) -> u32 {
        self.peers.get(peer as usize).map_or(0, |s| s.outstanding)
    }

    /// The best piece to start or continue with `peer`, among those it holds
    /// that still have an unrequested block, or `None`.
    ///
    /// The user's file preference comes first (lower rank wins, FR-12), then
    /// the boost (a file's first and last pieces), then the piece order's
    /// rank (a strategy). Within a rank a piece already
    /// started beats a fresh one, so pieces finish rather than many being
    /// half-built at once; then the rarer piece wins, unless the random
    /// first pieces are still being picked; then the tie-break, random or
    /// the lower index.
    pub fn rarest_missing_from(&self, peer: u32) -> Option<u32> {
        let slot = self.peers.get(peer as usize)?;
        // (file tier, boost, strategy rank, stage, availability, tie, piece).
        // Stage: 0 for a piece started by this peer's class (any started
        // piece when speed classes are off), 1 for a fresh piece, 2 for a
        // piece another class started.
        let mut best = None;
        let random_first = self.have_count < self.options.random_first;
        let randomise = random_first || self.options.random_ties;
        let speed = slot.speed;
        let suggested = &slot.suggested;
        let consider = |best: &mut Option<_>, piece: u32, fresh: bool| {
            let stage: u8 = if fresh {
                1
            } else if self.options.speed_classes
                && self.piece_class.get(&piece).is_some_and(|c| *c != speed)
            {
                2
            } else {
                0
            };
            let availability = self.availability(piece);
            let view = PieceView {
                piece,
                availability,
                started: !fresh,
                have_count: self.have_count,
                piece_count: self.piece_count,
            };
            let key = (
                self.priority.tier(piece),
                self.priority.boost(piece) - i8::from(suggested.contains(&piece)),
                self.priority.rank(&view),
                stage,
                if random_first { 0 } else { availability },
                if randomise { mix(self.options.seed, piece) } else { 0 },
                piece,
            );
            if best.is_none_or(|b| key < b) {
                *best = Some(key);
            }
        };
        for &piece in &self.partial {
            if bitfield_has(&slot.bitfield, self.piece_count, piece) && self.piece_free(piece) > 0 {
                consider(&mut best, piece, false);
            }
        }
        // Under a uniform rule a started piece always beats a fresh one, so
        // the scan over every piece is skipped.
        if best.is_some_and(|b| b.3 == 0) && self.priority.is_uniform() && suggested.is_empty() {
            return best.map(|b| b.6);
        }
        if self.partial.len() >= self.max_open_pieces {
            return best.map(|b| b.6);
        }
        for piece in 0..self.piece_count {
            if self.have[piece as usize]
                || !self.is_wanted(piece)
                || !bitfield_has(&slot.bitfield, self.piece_count, piece)
                || self.partial.contains(&piece)
            {
                continue;
            }
            consider(&mut best, piece, true);
        }
        best.map(|b| b.6)
    }

    /// Choose the next block to request from `peer`, or `Idle`.
    pub fn next_request(&mut self, peer: u32) -> Action {
        if !self.peer_may_send(peer) || self.is_complete() {
            return Action::Idle;
        }
        if self.outstanding_for(peer) >= self.max_requests_per_peer {
            return Action::Idle;
        }
        if !self.deadlines.is_empty() || !self.stream_deadlines.is_empty() {
            if let Some(piece) = self.deadline_piece_for(peer) {
                if let Some(begin) = self.first_free_block(piece) {
                    return self.issue(peer, piece, begin);
                }
            }
            if let Some((piece, begin)) = self.urgent_duplicate_for(peer, Instant::now()) {
                return self.issue(peer, piece, begin);
            }
        }
        if let Some(piece) = self.rarest_missing_from(peer) {
            if let Some(begin) = self.first_free_block(piece) {
                return self.issue(peer, piece, begin);
            }
        }
        if self.endgame_active() {
            if let Some((piece, begin)) = self.endgame_block(peer) {
                return self.issue(peer, piece, begin);
            }
        }
        Action::Idle
    }

    /// The first block of `piece` neither received nor requested.
    fn first_free_block(&self, piece: u32) -> Option<u32> {
        let received = self.received.get(&piece);
        (0..self.blocks_of(piece))
            .map(|b| b * self.block_size)
            .find(|begin| {
                !received.is_some_and(|s| s.contains(begin))
                    && !self.requests.contains_key(&(piece, *begin))
            })
    }

    /// During the endgame, a block this peer holds that is still on order
    /// from someone else and not from it, asked of the fewest peers so far.
    fn endgame_block(&self, peer: u32) -> Option<(u32, u32)> {
        let mut best = None;
        for &piece in &self.partial {
            if !self.peer_has_piece(peer, piece) {
                continue;
            }
            let received = self.received.get(&piece);
            for b in 0..self.blocks_of(piece) {
                let begin = b * self.block_size;
                if received.is_some_and(|s| s.contains(&begin)) {
                    continue;
                }
                let askers = self.requests.get(&(piece, begin));
                if askers.is_some_and(|v| v.contains(&peer)) {
                    continue;
                }
                let n = askers.map_or(0, Vec::len);
                if n >= MAX_ENDGAME_DUPLICATES {
                    continue;
                }
                let view = PieceView {
                    piece,
                    availability: self.availability(piece),
                    started: true,
                    have_count: self.have_count,
                    piece_count: self.piece_count,
                };
                let score = (
                    self.priority.tier(piece),
                    self.priority.boost(piece),
                    self.priority.rank(&view),
                    n,
                    piece,
                    begin,
                );
                if best.is_none_or(|current| score < current) {
                    best = Some(score);
                }
            }
        }
        best.map(|(_, _, _, _, piece, begin)| (piece, begin))
    }

    /// Record a request and hand it to the caller.
    fn issue(&mut self, peer: u32, piece: u32, begin: u32) -> Action {
        if !self.partial.contains(&piece) {
            let class = self.peer_speed(peer);
            self.piece_class.insert(piece, class);
        }
        let key = (piece, begin);
        let before = self.piece_free(piece);
        let askers = self.requests.entry(key).or_default();
        let new_block = askers.is_empty();
        askers.push(peer);
        if new_block {
            *self.requested_blocks.entry(piece).or_insert(0) += 1;
        }
        self.in_flight += 1;
        if let Some(slot) = self.peers.get_mut(peer as usize) {
            slot.outstanding += 1;
        }
        self.settle(piece, before);
        let length = self.block_size.min(self.piece_size(piece) - begin);
        Action::Request(BlockRequest {
            peer,
            piece,
            begin,
            length,
        })
    }

    /// Every peer that currently holds `piece` and may send, cheapest first.
    /// Used by the endgame phase to fan a piece out to several seeds.
    pub fn seeds_for_piece(&self, piece: u32) -> Vec<u32> {
        (0..self.peers.len() as u32)
            .filter(|p| self.peer_has_piece(*p, piece) && self.peer_may_send(*p))
            .collect()
    }
}

/// Whether bit `index` of a torrent with `piece_count` pieces is set in
/// `bits`. Bits beyond `piece_count` read as clear.
pub fn bitfield_has(bits: &[u8], piece_count: u32, index: u32) -> bool {
    if index >= piece_count {
        return false;
    }
    let byte = (index / 8) as usize;
    match bits.get(byte) {
        Some(b) => b & (0x80 >> (index % 8)) != 0,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bitfield with the listed pieces set.
    fn bits(piece_count: u32, have: &[u32]) -> Vec<u8> {
        let mut v = vec![0u8; (piece_count as usize).div_ceil(8)];
        for p in have {
            v[(p / 8) as usize] |= 0x80 >> (p % 8);
        }
        v
    }

    fn all_but(piece_count: u32, missing: &[u32]) -> Vec<u8> {
        let set: Vec<u32> = (0..piece_count).filter(|p| !missing.contains(p)).collect();
        bits(piece_count, &set)
    }

    #[test]
    fn the_have_map_reports_every_piece() {
        // The piece map reads this directly, so it must have exactly one entry
        // per piece and agree with `has_piece`.
        let mut s = Selector::new(20, 16_384);
        s.add_have(0);
        s.add_have(7);
        s.add_have(19);
        let flags = s.have_flags();
        assert_eq!(flags.len(), 20, "one entry per piece");
        for piece in 0..20u32 {
            assert_eq!(flags[piece as usize], s.has_piece(piece), "piece {piece}");
        }
    }

    #[test]
    fn a_torrent_with_no_pieces_has_an_empty_map() {
        // A magnet whose metadata has not arrived has nothing to draw.
        let s = Selector::new(0, 16_384);
        assert!(s.have_flags().is_empty());
        assert_eq!(s.piece_block_progress(0, 0), (0, 0));
    }

    #[test]
    fn a_short_piece_mid_torrent_is_requested_at_its_size() {
        // A v2-only torrent: piece 1 ends with its file.
        let s = Selector::new(4, 32 * 1024).with_block_size(16 * 1024).with_total_length(4 * 32 * 1024).with_short_pieces([(1, 5_000)]);
        assert_eq!(s.piece_size(1), 5_000);
        assert_eq!(s.piece_size(0), 32 * 1024);
        assert_eq!(s.piece_block_progress(1, 4 * 32 * 1024), (0, 1));
    }

    #[test]
    fn the_last_piece_is_shorter_than_the_rest() {
        // The map's block count for the final piece has to use the real
        // geometry, or its cell would show blocks that do not exist.
        let piece_len = 16_384u32;
        let pieces = 3u32;
        // Three full pieces plus a 5,000-byte tail.
        let total = u64::from(piece_len) * u64::from(pieces - 1) + 5_000;
        let s = Selector::new(pieces, piece_len);
        assert_eq!(s.piece_size_within(0, total), piece_len);
        assert_eq!(s.piece_size_within(pieces - 1, total), 5_000, "the tail");
        // A piece past the end has no size at all.
        assert_eq!(s.piece_size_within(pieces, total), 0);
        assert_eq!(s.piece_size_within(999, total), 0);
    }

    #[test]
    fn block_progress_counts_within_the_piece() {
        // A piece part-way through reports real sub-piece progress, which is
        // what the map's detail row draws.
        let piece_len = 32_768u32; // two 16 KiB blocks
        let mut s = Selector::new(4, piece_len).with_block_size(16 * 1024);
        assert_eq!(s.piece_block_progress(1, u64::from(piece_len) * 4), (0, 2));
        s.block_delivered(0, 1, 0);
        assert_eq!(
            s.piece_block_progress(1, u64::from(piece_len) * 4),
            (1, 2),
            "one block in"
        );
    }

    #[test]
    fn a_held_piece_reports_no_block_progress() {
        // A verified piece has no in-progress state, so the detail row is not
        // drawn for it even if blocks were once recorded.
        let mut s = Selector::new(4, 32_768);
        s.add_have(1);
        assert_eq!(s.piece_block_progress(1, 32_768 * 4), (0, 0));
        assert!(s.piece_block_offsets(1).is_empty());
    }

    #[test]
    fn block_offsets_come_back_sorted() {
        // The painter draws them left to right, so unsorted offsets would make
        // the bar look wrong.
        let mut s = Selector::new(4, 128 * 1024);
        s.block_delivered(0, 2, 32_768);
        s.block_delivered(0, 2, 0);
        s.block_delivered(0, 2, 16_384);
        assert_eq!(
            s.piece_block_offsets(2),
            vec![0, 16_384, 32_768],
            "ascending"
        );
    }

    #[test]
    fn block_progress_is_never_above_the_total() {
        // A duplicate delivery must not inflate the count past the block total.
        let mut s = Selector::new(4, 32_768);
        for _ in 0..5 {
            s.block_delivered(0, 0, 0);
        }
        let (held, total) = s.piece_block_progress(0, 32_768 * 4);
        assert!(held <= total, "{held} <= {total}");
    }

    #[test]
    fn bitfield_probe_matches_builder() {
        let b = bits(20, &[0, 7, 19]);
        assert!(bitfield_has(&b, 20, 0));
        assert!(!bitfield_has(&b, 20, 1));
        assert!(bitfield_has(&b, 20, 7));
        assert!(bitfield_has(&b, 20, 19));
        assert!(!bitfield_has(&b, 20, 20), "beyond the piece count");
    }

    #[test]
    fn reservoir_is_bounded_and_evicts_oldest() {
        let mut r = Reservoir::with_capacity(4);
        for i in 0..10 {
            r.record(i, 0);
        }
        assert_eq!(r.len(), 4, "capacity is respected");
        assert_eq!(r.capacity(), 4);
        // The oldest samples were evicted, so piece 0 is no longer recorded.
        assert_eq!(r.availability(0), 0);
        assert_eq!(r.availability(9), 1);
    }

    #[test]
    fn availability_counts_holders() {
        let mut r = Reservoir::new();
        r.record(5, 0);
        r.record(5, 1);
        r.record(5, 2);
        r.record(6, 0);
        assert_eq!(r.availability(5), 3);
        assert_eq!(r.availability(6), 1);
        assert_eq!(r.availability(7), 0);
    }

    #[test]
    fn removing_a_peer_clears_its_samples() {
        let mut r = Reservoir::new();
        r.record(1, 0);
        r.record(1, 1);
        r.record(1, 2);
        assert_eq!(r.availability(1), 3);
        r.remove_peer(1);
        assert_eq!(r.availability(1), 2, "only peer 1's sample is dropped");
    }

    #[test]
    fn the_default_rule_leaves_rarest_first_unchanged() {
        // The shipped configuration has no file preference, so selection must be
        // byte-for-byte what it was: piece 3 is held only by peer 0, so rarity
        // picks it despite the higher index.
        let mut s = Selector::new(4, 16 * 1024);
        s.add_peer(0, bits(4, &[0, 1, 3]));
        s.add_peer(1, bits(4, &[0, 1]));
        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(r.piece, 3, "rarity still decides by default");
    }

    #[test]
    fn a_priority_rule_overrides_rarity() {
        // Pieces 0 and 1 are equally rare, but a rule that wants piece 1 first
        // must win. This is the behaviour the architecture exists for: rarity is
        // the tie-break, not the primary key.
        let inert: Selector<NoPreference> = Selector::new(3, 16 * 1024);
        let rule = Precomputed::new(vec![10, 0, 20]);
        let mut s: Selector<Precomputed> = inert.with_priority(rule);
        s.add_peer(0, bits(3, &[0, 1, 2]));

        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(r.piece, 1, "the rule picked the piece it prefers");
    }

    #[test]
    fn rarity_still_decides_when_the_rule_cannot_distinguish() {
        // Every piece ranked equally, so the rule is silent and rarity must
        // still produce rarest-first rather than index order.
        let inert: Selector<NoPreference> = Selector::new(4, 16 * 1024);
        let rule = Precomputed::new(vec![0, 0, 0, 0]);
        let mut s: Selector<Precomputed> = inert.with_priority(rule);
        s.add_peer(0, bits(4, &[0, 1, 3]));
        s.add_peer(1, bits(4, &[0, 1]));
        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(r.piece, 3, "the rarest piece wins when the rule is silent");
    }

    #[test]
    fn a_rule_reorders_the_request_sequence() {
        // The observable effect, not just the choice: across a run of requests the
        // preferred piece's blocks come first, and the torrent still completes.
        //
        // Two 1000-byte pieces of four 256-byte blocks each. The small file (300
        // bytes) sits inside the second piece, so the rule puts that piece first
        // while both remain requested — the ordering property FR-12 requires.
        let layout = FileLayout::new(vec![(0, 1_000), (1_000, 300)]);
        let scores = layout.score_by_smallest_file(1_000, 2);
        assert_eq!(scores[0], 1_000, "piece 0 holds only the large file");
        assert_eq!(scores[1], 300, "piece 1 holds the small file");
        let inert: Selector<NoPreference> = Selector::new(2, 1_000).with_block_size(256);
        let mut s: Selector<Precomputed> = inert.with_priority(Precomputed::from_scores(&scores));
        s.add_peer(0, bits(2, &[0, 1]));

        let mut order = Vec::new();
        // Blocks are delivered one at a time; the piece is only marked held by
        // `add_have`, which the engine does once verification passes. The test
        // does the same so the sequence covers both pieces.
        for _ in 0..16 {
            match s.next_request(0) {
                Action::Request(r) => {
                    order.push(r.piece);
                    s.block_delivered(0, r.piece, r.begin);
                    // A piece whose every block has arrived is verified here.
                    let (held, total) = s.piece_block_progress(r.piece, 2_000);
                    if total > 0 && held >= total {
                        s.add_have(r.piece);
                    }
                }
                Action::Idle => break,
            }
        }
        // Every block of the piece holding the small file precedes the other,
        // because the rule is consulted per request (FR-12).
        assert_eq!(order[0], 1, "the small file's piece goes first: {order:?}");
        // And nothing is deselected: both files are still downloaded, which is
        // what makes a rule a reordering rather than a selection.
        assert!(order.contains(&0), "the large file is still downloaded: {order:?}");
        assert!(order.contains(&1), "the small file is downloaded");
    }

    #[test]
    fn installing_a_rule_preserves_the_selector_state() {
        // The rule is re-seated rather than rebuilt, so the peer bitfields and
        // the in-flight set survive; otherwise installing a rule mid-download
        // would discard them.
        let mut s = Selector::new(4, 16 * 1024);
        s.add_peer(0, bits(4, &[0, 1, 2, 3]));
        let Action::Request(first) = s.next_request(0) else {
            panic!("expected a request")
        };
        let in_flight_before = s.in_flight_count();

        let rule = Precomputed::new(vec![3, 2, 1, 0]);
        let mut s: Selector<Precomputed> = s.with_priority(rule);
        assert_eq!(s.in_flight_count(), in_flight_before, "in-flight survived");
        assert!(s.peer_has_piece(0, 0), "the peer bitfield survived");

        // And the rule is in force immediately, without re-asking for the block
        // already outstanding.
        match s.next_request(0) {
            Action::Request(r) => assert_ne!(r.piece, first.piece, "moved on"),
            Action::Idle => panic!("idle unexpectedly"),
        }
    }

    #[test]
    fn requests_rarest_piece_first() {
        // Piece 3 is held only by peer 0; pieces 0 and 1 are held by both.
        // Rarest-first must ask peer 0 for piece 3, even though its index is
        // higher, because it is the hardest piece to find elsewhere.
        let mut s = Selector::new(4, 16 * 1024);
        s.add_peer(0, bits(4, &[0, 1, 3]));
        s.add_peer(1, bits(4, &[0, 1]));

        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(r.piece, 3, "the rarest held piece is requested first");
        assert_eq!(r.peer, 0);
        assert_eq!(r.begin, 0);
        assert_eq!(r.length, 16 * 1024);
    }

    #[test]
    fn peer_only_requests_pieces_it_actually_has() {
        // Peer 0 lacks piece 2, so it must never be asked for it.
        let mut s = Selector::new(4, 16 * 1024);
        s.add_peer(0, bits(4, &[0, 1, 3]));
        for _ in 0..3 {
            match s.next_request(0) {
                Action::Request(r) => assert_ne!(r.piece, 2, "requested a piece it lacks"),
                Action::Idle => {}
            }
        }
    }

    #[test]
    fn ties_break_toward_the_lowest_index() {
        // With equal availability the lowest missing index wins, so the
        // scheduler is deterministic.
        let mut s = Selector::new(4, 16 * 1024);
        s.add_peer(0, all_but(4, &[]));
        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(r.piece, 0);
    }

    /// The piece the selector would ask `peer` for next.
    fn next_piece<P: PiecePriority>(s: &mut Selector<P>, peer: u32) -> u32 {
        match s.next_request(peer) {
            Action::Request(r) => r.piece,
            Action::Idle => panic!("expected a request"),
        }
    }

    #[test]
    fn random_ties_spread_the_first_pick_across_torrents() {
        // Equal availability: with random ties on, different seeds start on
        // different pieces, so peers running this client do not all ask for
        // piece 0.
        let firsts: BTreeSet<u32> = (0..20u64)
            .map(|seed| {
                let mut s = Selector::new(64, 16 * 1024);
                s.set_pick_options(PickOptions { random_first: 0, random_ties: true, seed, ..PickOptions::default() });
                s.add_peer(0, all_but(64, &[]));
                next_piece(&mut s, 0)
            })
            .collect();
        assert!(firsts.len() > 5, "only {firsts:?}");
    }

    #[test]
    fn random_ties_still_prefer_the_rarer_piece() {
        for seed in 0..20u64 {
            let mut s = Selector::new(8, 16 * 1024);
            s.set_pick_options(PickOptions { random_first: 0, random_ties: true, seed, ..PickOptions::default() });
            s.add_peer(0, all_but(8, &[]));
            s.add_peer(1, all_but(8, &[5]));
            assert_eq!(next_piece(&mut s, 0), 5, "piece 5 is rarest (seed {seed})");
        }
    }

    #[test]
    fn the_random_first_pieces_ignore_rarity_then_rarest_first_resumes() {
        // Piece 5 is the rarest. While no piece is held, the pick is random,
        // so across seeds it is not always 5; once enough are held, it is.
        let mut not_rarest = 0;
        for seed in 0..20u64 {
            let mut s = Selector::new(8, 16 * 1024);
            s.set_pick_options(PickOptions { random_first: 2, random_ties: false, seed, ..PickOptions::default() });
            s.add_peer(0, all_but(8, &[]));
            s.add_peer(1, all_but(8, &[5]));
            if next_piece(&mut s, 1) != 5 {
                not_rarest += 1;
            }
            for p in [0u32, 1] {
                s.cancel_piece(p);
                s.add_have(p);
            }
            // Ask a peer with nothing in flight; started pieces still go
            // first, so drop everything outstanding.
            for p in 0..8 {
                s.cancel_piece(p);
                s.reset_piece_blocks(p);
            }
            assert_eq!(next_piece(&mut s, 0), 5, "rarest first after two (seed {seed})");
        }
        assert!(not_rarest > 0, "the first pick was always the rarest");
    }

    #[test]
    fn exact_availability_counts_every_peer() {
        // Two hundred pieces and ninety peers: 18,000 sightings overflow the
        // 10,000-sample reservoir, so the estimate forgets the early peers.
        let pieces = 200u32;
        let mut s = Selector::new(pieces, 16 * 1024);
        s.set_exact_availability(true);
        for peer in 0..90 {
            s.add_peer(peer, all_but(pieces, &[]));
        }
        assert_eq!(s.availability(0), 90);
        assert!(s.reservoir().availability(0) < 90);
        s.peer_got_piece(0, 0); // already held: no change
        s.remove_peer(3);
        assert_eq!(s.availability(0), 89);
        s.set_bitfield(4, all_but(pieces, &[0]));
        assert_eq!(s.availability(0), 88, "a replaced bitfield is not double counted");
        assert_eq!(s.availability(1), 89);
        s.set_exact_availability(false);
        assert!(!s.exact_availability());
    }

    #[test]
    fn exact_availability_built_late_matches_the_peers() {
        let mut s = Selector::new(8, 16 * 1024);
        s.add_peer(0, all_but(8, &[1]));
        s.add_peer(1, all_but(8, &[]));
        s.set_exact_availability(true);
        assert_eq!(s.availability(0), 2);
        assert_eq!(s.availability(1), 1);
        s.peer_got_piece(0, 1);
        assert_eq!(s.availability(1), 2);
    }

    #[test]
    fn a_strategy_ranks_ahead_of_rarity() {
        // Sequential with a window of one: piece 0 first, though piece 5 is
        // rarer.
        let mut s = Selector::new(8, 16 * 1024).with_priority(StrategyRule(strategy::Sequential { window: 1 }));
        s.add_peer(0, all_but(8, &[]));
        s.add_peer(1, all_but(8, &[5]));
        assert_eq!(next_piece(&mut s, 0), 0);
    }

    /// Four-block pieces; peer 0 fast, peer 1 slow, both holding everything.
    fn two_speeds(pieces: u32, classes: bool) -> Selector {
        let mut s = Selector::new(pieces, 64 * 1024);
        s.set_pick_options(PickOptions { speed_classes: classes, ..PickOptions::default() });
        s.add_peer(0, all_but(pieces, &[]));
        s.add_peer(1, all_but(pieces, &[]));
        s.set_peer_rate(0, 10_000_000.0);
        s.set_peer_rate(1, 1_000.0);
        s
    }

    #[test]
    fn a_peer_is_classed_by_how_long_a_piece_would_take() {
        let piece = 256 * 1024;
        assert_eq!(SpeedClass::of(0.0, piece), SpeedClass::Slow);
        assert_eq!(SpeedClass::of(f64::from(piece) / 2.0, piece), SpeedClass::Fast);
        assert_eq!(SpeedClass::of(f64::from(piece) / 10.0, piece), SpeedClass::Medium);
        assert_eq!(SpeedClass::of(f64::from(piece) / 60.0, piece), SpeedClass::Slow);
    }

    #[test]
    fn a_slow_peer_leaves_a_fast_peers_piece_alone() {
        let mut s = two_speeds(4, true);
        assert_eq!(next_piece(&mut s, 0), 0, "the fast peer starts piece 0");
        assert_ne!(next_piece(&mut s, 1), 0, "the slow peer starts its own");
        assert_eq!(next_piece(&mut s, 0), 0, "the fast peer continues piece 0");

        // Without classes the slow peer joins the started piece.
        let mut s = two_speeds(4, false);
        assert_eq!(next_piece(&mut s, 0), 0);
        assert_eq!(next_piece(&mut s, 1), 0);
    }

    #[test]
    fn a_slow_peer_joins_another_class_once_nothing_else_is_left() {
        let mut s = two_speeds(1, true);
        assert_eq!(next_piece(&mut s, 0), 0);
        assert_eq!(next_piece(&mut s, 1), 0, "the only piece left is shared");
    }

    #[test]
    fn a_finished_piece_forgets_its_class() {
        let mut s = two_speeds(2, true);
        assert_eq!(next_piece(&mut s, 0), 0);
        s.cancel_piece(0);
        s.reset_piece_blocks(0);
        assert!(s.piece_class.is_empty(), "no piece is open");
    }

    #[test]
    fn a_piece_with_a_deadline_goes_first_even_past_the_open_cap() {
        let mut s = Selector::new(8, 16 * 1024);
        s.add_peer(0, all_but(8, &[]));
        s.add_peer(1, all_but(8, &[5]));
        s.set_max_open_pieces(1);
        assert_eq!(next_piece(&mut s, 0), 5, "rarest first");
        s.set_piece_deadline(6, Some(Instant::now() + Duration::from_secs(60)));
        assert_eq!(next_piece(&mut s, 0), 6, "the deadline wins, past the cap of one");
        s.add_have(6);
        assert_eq!(s.deadline(6), None, "a held piece forgets its deadline");
        s.set_piece_deadline(6, Some(Instant::now()));
        assert_eq!(s.deadline(6), None, "nor can a held piece get one");
    }

    #[test]
    fn the_earlier_deadline_goes_first() {
        let mut s = Selector::new(8, 16 * 1024);
        s.add_peer(0, all_but(8, &[]));
        let now = Instant::now();
        s.set_piece_deadline(2, Some(now + Duration::from_secs(9)));
        s.set_piece_deadline(7, Some(now + Duration::from_secs(3)));
        assert_eq!(next_piece(&mut s, 0), 7);
        assert_eq!(next_piece(&mut s, 0), 2);
    }

    #[test]
    fn the_stream_window_follows_the_first_missing_piece() {
        let mut s = Selector::new(10, 16 * 1024);
        s.add_peer(0, all_but(10, &[]));
        s.add_peer(1, all_but(10, &[9]));
        s.set_stream(Some(3));
        s.add_have(0);
        s.add_have(2);
        let now = Instant::now();
        s.refresh_stream(now);
        let window: Vec<u32> = (0..10).filter(|p| s.deadline(*p).is_some()).collect();
        assert_eq!(window, [1, 3, 4], "held pieces are skipped");
        assert!(s.deadline(1) < s.deadline(3));
        assert_eq!(next_piece(&mut s, 0), 1, "the playback position, not the rare piece 9");
        s.add_have(1);
        s.refresh_stream(now);
        let window: Vec<u32> = (0..10).filter(|p| s.deadline(*p).is_some()).collect();
        assert_eq!(window, [3, 4, 5]);
        s.set_stream(None);
        assert!((0..10).all(|p| s.deadline(p).is_none()));
    }

    #[test]
    fn an_urgent_block_is_also_asked_of_a_faster_peer_but_not_a_slow_one() {
        // One single-block piece with a deadline now, asked of peer 0.
        let mut s = Selector::new(2, 16 * 1024);
        for peer in 0..3 {
            s.add_peer(peer, all_but(2, &[]));
        }
        s.set_peer_rate(1, 10_000_000.0);
        s.set_piece_deadline(0, Some(Instant::now()));
        assert_eq!(next_piece(&mut s, 0), 0);
        assert_eq!(next_piece(&mut s, 2), 1, "a slow peer does not duplicate");
        assert_eq!(next_piece(&mut s, 1), 0, "a fast one does");
        s.block_delivered(1, 0, 0);
        assert_eq!(s.take_cancels(), [(0, 0, 0)], "the slower copy is cancelled");
    }

    #[test]
    fn a_suggested_piece_is_boosted_for_the_peer_that_suggested_it() {
        let mut s = Selector::new(8, 16 * 1024);
        s.add_peer(0, all_but(8, &[]));
        s.add_peer(1, all_but(8, &[]));
        s.add_peer(2, all_but(8, &[5]));
        s.suggest(0, 6);
        assert_eq!(next_piece(&mut s, 0), 6, "the suggestion beats the rarer piece 5");
        assert_eq!(next_piece(&mut s, 1), 5, "another peer is unaffected");
        s.add_have(6);
        assert!(s.peers[0].suggested.is_empty(), "a held piece is no longer suggested");
    }

    #[test]
    fn picking_within_a_set_takes_only_its_pieces() {
        let mut s = Selector::new(8, 16 * 1024);
        s.add_peer(0, all_but(8, &[3]));
        assert_eq!(s.next_request_in(0, &[3]), Action::Idle, "the peer lacks piece 3");
        let Action::Request(r) = s.next_request_in(0, &[3, 6]) else { panic!() };
        assert_eq!(r.piece, 6);
        assert_eq!(s.next_request_in(0, &[6]), Action::Idle, "its only block is on order");
    }

    /// A strategy installed as the selector's rule.
    struct StrategyRule<S>(S);

    impl<S: PieceStrategy> PiecePriority for StrategyRule<S> {
        fn priority(&self, _piece: u32) -> Priority {
            0
        }
        fn rank(&self, view: &PieceView) -> Priority {
            self.0.rank(view)
        }
        fn is_uniform(&self) -> bool {
            self.0.is_uniform()
        }
    }

    #[test]
    fn does_not_request_pieces_we_have() {
        let mut s = Selector::new(4, 16 * 1024);
        s.add_peer(0, all_but(4, &[]));
        s.add_have(0);
        s.add_have(1);
        let req = s.next_request(0);
        assert_ne!(req, Action::Idle);
        if let Action::Request(r) = req {
            assert!(r.piece >= 2, "never re-requests a held piece");
        }
    }

    #[test]
    fn complete_torrent_requests_nothing() {
        let mut s = Selector::new(2, 16 * 1024);
        s.add_peer(0, all_but(2, &[]));
        for p in 0..2 {
            s.add_have(p);
        }
        assert!(s.is_complete());
        assert_eq!(s.next_request(0), Action::Idle);
    }

    #[test]
    fn respects_pipeline_depth_per_peer() {
        let mut s = Selector::new(2, 16 * 1024).with_pipeline_depth(2);
        s.add_peer(0, all_but(2, &[]));
        // Two 16 KiB blocks in a 16 KiB piece means one request fills depth.
        // A 64 KiB piece with 16 KiB blocks gives four blocks.
        let mut s = Selector::new(1, 64 * 1024).with_pipeline_depth(2);
        s.add_peer(0, all_but(1, &[]));
        assert!(matches!(s.next_request(0), Action::Request(_)));
        assert!(matches!(s.next_request(0), Action::Request(_)));
        // The third exceeds the depth.
        assert_eq!(s.next_request(0), Action::Idle);
    }

    #[test]
    fn does_not_double_request_outside_endgame() {
        let mut s = Selector::new(1, 64 * 1024);
        s.add_peer(0, all_but(1, &[]));
        s.add_peer(1, all_but(1, &[]));
        assert!(matches!(s.next_request(0), Action::Request(_)));
        // Peer 1 must not be given the same block until it is delivered.
        let second = s.next_request(1);
        if let Action::Request(r) = second {
            assert_ne!((r.piece, r.begin), (0, 0), "block 0 is already requested");
        }
    }

    #[test]
    fn endgame_allows_a_duplicate_request() {
        let mut s = Selector::new(1, 64 * 1024);
        s.add_peer(0, all_but(1, &[]));
        s.add_peer(1, all_but(1, &[]));
        s.enter_endgame();
        assert!(s.endgame_active());
        assert!(matches!(s.next_request(0), Action::Request(_)));
        // In endgame the same block may go to a second seed.
        assert!(matches!(s.next_request(1), Action::Request(_)));
    }

    #[test]
    fn a_delivered_block_is_not_re_requested() {
        // Regression: the scheduler once tracked only in-flight blocks, so a
        // delivered block became immediately eligible again and a multi-block
        // piece could never advance past its first block.
        let mut s = Selector::new(1, 64 * 1024);
        s.add_peer(0, all_but(1, &[]));
        let Action::Request(a) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(a.begin, 0);
        s.block_delivered(0, 0, 0);
        // The next request must be the following block, not a repeat.
        let Action::Request(b) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(b.begin, 16 * 1024, "the next block, not a repeat");
    }

    #[test]
    fn a_multi_block_piece_completes_in_order() {
        // Four blocks of 16 KiB in a 64 KiB piece: each is requested once.
        let mut s = Selector::new(1, 64 * 1024);
        s.add_peer(0, all_but(1, &[]));
        let mut seen = Vec::new();
        for _ in 0..4 {
            match s.next_request(0) {
                Action::Request(r) => {
                    seen.push(r.begin);
                    s.block_delivered(0, r.piece, r.begin);
                }
                Action::Idle => break,
            }
        }
        assert_eq!(
            seen,
            vec![0, 16 * 1024, 32 * 1024, 48 * 1024],
            "every block requested exactly once, in order"
        );
        assert_eq!(s.next_request(0), Action::Idle, "the piece is fully requested");
    }

    #[test]
    fn invalidating_a_piece_re_requests_every_block() {
        // NFR-23: a piece that failed its hash must be fetched again in full.
        let mut s = Selector::new(1, 64 * 1024);
        s.add_peer(0, all_but(1, &[]));
        for _ in 0..4 {
            if let Action::Request(r) = s.next_request(0) {
                s.block_delivered(0, r.piece, r.begin);
            }
        }
        assert_eq!(s.next_request(0), Action::Idle, "nothing left to request");

        // The piece fails verification.
        s.add_have(0);
        s.remove_have(0);
        // All four blocks are eligible again.
        let mut count = 0;
        while let Action::Request(_) = s.next_request(0) {
            count += 1;
            if count > 8 {
                break;
            }
        }
        assert_eq!(count, 4, "every block is re-requested after a hash failure");
    }

    #[test]
    fn scheduler_ignores_choke_state_by_design() {
        // Choke and interest belong to the peer layer, which gates calls into
        // this scheduler. A registered peer is therefore schedulable, and the
        // peer layer is what refuses to ask a choked peer.
        let mut s = Selector::new(2, 16 * 1024);
        s.add_peer(0, all_but(2, &[]));
        assert!(s.peer_may_send(0), "a registered peer is schedulable");
        assert!(!s.peer_may_send(9), "an unknown peer is not");
        assert!(matches!(s.next_request(0), Action::Request(_)));
    }

    #[test]
    fn an_unknown_peer_is_schedulable_for_nothing() {
        let mut s = Selector::new(2, 16 * 1024);
        assert_eq!(s.next_request(7), Action::Idle);
    }

    #[test]
    fn unknown_peer_gets_nothing() {
        let mut s = Selector::new(2, 16 * 1024);
        assert_eq!(s.next_request(99), Action::Idle);
    }

    #[test]
    fn block_geometry_splits_a_piece() {
        let s = Selector::new(1, 40 * 1024).with_block_size(16 * 1024);
        assert_eq!(s.blocks_in(40 * 1024), 3, "ceil(40960 / 16384)");

        let mut s = s;
        s.add_peer(0, all_but(1, &[]));
        let Action::Request(a) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(a.begin, 0);
        assert_eq!(a.length, 16 * 1024);
        let Action::Request(b) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(b.begin, 16 * 1024);
        let Action::Request(c) = s.next_request(0) else {
            panic!("expected a request")
        };
        // The final block is short.
        assert_eq!(c.begin, 32 * 1024);
        assert_eq!(c.length, 8 * 1024);
        assert_eq!(s.next_request(0), Action::Idle, "piece is fully requested");
    }

    #[test]
    fn delivered_block_frees_the_slot() {
        let mut s = Selector::new(1, 64 * 1024).with_pipeline_depth(1);
        s.add_peer(0, all_but(1, &[]));
        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!(s.next_request(0), Action::Idle, "depth 1 is full");
        s.block_delivered(0, r.piece, r.begin);
        assert_eq!(s.in_flight_count(), 0);
        assert!(matches!(s.next_request(0), Action::Request(_)));
    }

    #[test]
    fn removing_a_peer_cancels_its_requests() {
        let mut s = Selector::new(1, 64 * 1024);
        s.add_peer(0, all_but(1, &[]));
        s.next_request(0);
        assert_eq!(s.in_flight_count(), 1);
        s.remove_peer(0);
        assert_eq!(s.in_flight_count(), 0, "requests are dropped with the peer");
    }

    #[test]
    fn completing_a_piece_clears_only_that_pieces_requests() {
        // Two peers each request piece 0 (the rarest). Completing piece 0 must
        // clear both, leaving a request for a different piece still in flight.
        let mut s = Selector::new(3, 16 * 1024).with_pipeline_depth(1);
        s.add_peer(0, bits(3, &[0, 1]));
        s.add_peer(1, bits(3, &[0, 2]));

        // Peer 0 asks for piece 0 (held by both, so it is the rarest it can get).
        let first = s.next_request(0);
        let first_piece = match first {
            Action::Request(r) => r.piece,
            Action::Idle => panic!("expected a request"),
        };
        // Peer 1 sees the same rarest piece, but that block is already in
        // flight, so it moves to its next candidate.
        let second = s.next_request(1);
        let second_piece = match second {
            Action::Request(r) => r.piece,
            Action::Idle => panic!("expected a request"),
        };
        assert_ne!(first_piece, second_piece, "peers took different pieces");
        assert_eq!(s.in_flight_count(), 2);

        s.add_have(first_piece);
        assert_eq!(
            s.in_flight_count(),
            1,
            "only the completed piece's request is cleared"
        );
    }

    #[test]
    fn a_verified_piece_can_be_invalidated() {
        // NFR-23: a hash mismatch must return the piece to the missing set.
        let mut s = Selector::new(1, 16 * 1024);
        s.add_peer(0, all_but(1, &[]));
        s.add_have(0);
        assert!(s.is_complete());
        s.remove_have(0);
        assert!(!s.is_complete());
        assert!(matches!(s.next_request(0), Action::Request(_)));
    }

    #[test]
    fn seeds_for_piece_lists_capable_peers() {
        let mut s = Selector::new(2, 16 * 1024);
        s.add_peer(0, bits(2, &[0]));
        s.add_peer(1, bits(2, &[0, 1]));
        s.add_peer(2, bits(2, &[1]));
        let seeds = s.seeds_for_piece(0);
        assert!(seeds.contains(&0) && seeds.contains(&1));
        assert!(!seeds.contains(&2), "peer 2 lacks piece 0");
    }

    #[test]
    fn have_bytes_tracks_progress() {
        let s = Selector::new(4, 16 * 1024);
        let total = 4 * 16 * 1024;
        let mut s = s;
        s.add_have(0);
        s.add_have(1);
        assert_eq!(s.have_count(), 2);
        assert_eq!(s.have_bytes(total), 2 * 16 * 1024);
        for p in 2..4 {
            s.add_have(p);
        }
        assert_eq!(s.have_bytes(total), total, "complete means total bytes");
    }

    #[test]
    fn repeated_bitfield_does_not_double_count() {
        let mut s = Selector::new(2, 16 * 1024);
        s.add_peer(0, bits(2, &[0, 1]));
        let first = s.reservoir().availability(0);
        s.set_bitfield(0, bits(2, &[0, 1]));
        assert_eq!(
            s.reservoir().availability(0),
            first,
            "re-sending a bitfield must not inflate availability"
        );
    }

    #[test]
    fn the_last_piece_is_requested_at_its_real_size() {
        // Three pieces of 32 KiB, but the torrent is 70 KiB: the last piece
        // is 6 KiB, one short block. Requesting it at full size asked for
        // bytes that do not exist, so the torrent never finished.
        let mut s = Selector::new(3, 32 * 1024).with_total_length(70 * 1024);
        s.add_peer(0, bits(3, &[2]));
        let Action::Request(r) = s.next_request(0) else {
            panic!("expected a request")
        };
        assert_eq!((r.piece, r.begin, r.length), (2, 0, 6 * 1024));
        assert_eq!(s.next_request(0), Action::Idle, "one block is the whole piece");
    }

    #[test]
    fn the_endgame_waits_until_every_block_is_spoken_for() {
        // It used to begin once ten requests were out, which is at once, and
        // then never ended: every block was fetched twice all download long.
        let mut s = Selector::new(4, 64 * 1024).with_pipeline_depth(250);
        s.add_peer(0, all_but(4, &[]));
        for _ in 0..15 {
            assert!(matches!(s.next_request(0), Action::Request(_)));
        }
        assert!(!s.endgame_active(), "one block is still unrequested");
        assert!(matches!(s.next_request(0), Action::Request(_)));
        assert!(s.endgame_active(), "every block is now requested");
    }

    #[test]
    fn an_idle_rarest_piece_does_not_idle_the_peer() {
        // Piece 1 is the rarest, but its only block is already on order from
        // peer 0. Peer 1 must get piece 0 rather than nothing.
        let mut s = Selector::new(2, 16 * 1024);
        s.add_peer(0, bits(2, &[1]));
        s.add_peer(1, all_but(2, &[]));
        s.add_peer(2, bits(2, &[0]));
        assert!(matches!(s.next_request(0), Action::Request(r) if r.piece == 1));
        assert!(matches!(s.next_request(1), Action::Request(r) if r.piece == 0));
    }

    #[test]
    fn a_started_piece_is_finished_before_a_new_one_starts() {
        // Each half-built piece holds a budget reservation (NFR-7), so a peer
        // continues a started piece instead of opening another.
        let mut s = Selector::new(3, 32 * 1024).with_pipeline_depth(1);
        s.add_peer(0, all_but(3, &[]));
        s.add_peer(1, all_but(3, &[]));
        let Action::Request(a) = s.next_request(0) else { panic!() };
        let Action::Request(b) = s.next_request(1) else { panic!() };
        assert_eq!(a.piece, b.piece, "the second peer joins the started piece");
        assert_ne!(a.begin, b.begin);
    }

    #[test]
    fn an_endgame_block_is_asked_of_at_most_two_peers() {
        let mut s = Selector::new(1, 16 * 1024);
        for p in 0..4 {
            s.add_peer(p, all_but(1, &[]));
        }
        assert!(matches!(s.next_request(0), Action::Request(_)));
        assert!(s.endgame_active());
        assert!(matches!(s.next_request(1), Action::Request(_)), "one duplicate");
        assert_eq!(s.next_request(2), Action::Idle, "but not a third");
        // Delivery queues a cancel for the other peer's duplicate.
        s.block_delivered(0, 0, 0);
        assert_eq!(s.take_cancels(), vec![(1, 0, 0)]);
        assert_eq!(s.in_flight_count(), 0);
    }

    #[test]
    fn a_have_message_updates_one_piece() {
        let mut s = Selector::new(16, 16 * 1024);
        s.add_peer(0, bits(16, &[]));
        s.peer_got_piece(0, 9);
        assert!(s.peer_has_piece(0, 9));
        assert_eq!(s.reservoir().availability(9), 1);
        s.peer_got_piece(0, 9);
        assert_eq!(s.reservoir().availability(9), 1, "a repeat is not counted twice");
        assert!(matches!(s.next_request(0), Action::Request(r) if r.piece == 9));
    }

    #[test]
    fn the_bookkeeping_survives_a_full_download_with_churn() {
        // Drive a whole torrent through requests, deliveries, a choke, a
        // departure, and a failed hash, and check the derived counts never
        // drift from the truth.
        let mut s = Selector::new(20, 48 * 1024).with_total_length(20 * 48 * 1024 - 5000);
        for p in 0..3 {
            s.add_peer(p, all_but(20, &[]));
        }
        let mut rounds = 0;
        while !s.is_complete() {
            rounds += 1;
            assert!(rounds < 10_000, "the download finishes");
            for p in 0..3 {
                if let Action::Request(r) = s.next_request(p) {
                    if rounds % 7 == 0 {
                        s.cancel_block(r.piece, r.begin); // choked
                        continue;
                    }
                    s.block_delivered(p, r.piece, r.begin);
                    let (held, total) = s.piece_block_progress(r.piece, s.total_length);
                    if held == total {
                        if rounds == 50 {
                            s.add_have(r.piece);
                            s.remove_have(r.piece); // bad hash
                        } else {
                            s.add_have(r.piece);
                        }
                    }
                }
            }
            if rounds == 30 {
                s.remove_peer(2);
                s.add_peer(2, all_but(20, &[]));
            }
            let fresh = {
                let mut t = s.clone();
                t.recount();
                (t.free_blocks, t.in_flight, t.partial.clone())
            };
            assert_eq!((s.free_blocks, s.in_flight, s.partial.clone()), fresh);
        }
        assert_eq!(s.in_flight_count(), 0);
        assert!(!s.endgame_active());
    }

    #[test]
    fn a_lost_block_is_requested_again() {
        // The engine drops a block whose piece buffer the budget refused. The
        // selector had marked it received, so it was never asked for again
        // and the piece, and soon the whole download, stalled.
        let mut s = Selector::new(1, 32 * 1024);
        s.add_peer(0, all_but(1, &[]));
        let Action::Request(r) = s.next_request(0) else { panic!() };
        s.block_delivered(0, r.piece, r.begin);
        s.block_lost(r.piece, r.begin);
        let Action::Request(again) = s.next_request(0) else { panic!() };
        assert_eq!((again.piece, again.begin), (r.piece, r.begin));
    }

    #[test]
    fn no_new_piece_starts_past_the_open_piece_cap() {
        let mut s = Selector::new(4, 16 * 1024).with_pipeline_depth(10);
        s.set_max_open_pieces(2);
        s.add_peer(0, all_but(4, &[]));
        assert!(matches!(s.next_request(0), Action::Request(_)));
        assert!(matches!(s.next_request(0), Action::Request(_)));
        assert_eq!(s.open_pieces(), 2);
        assert_eq!(s.next_request(0), Action::Idle, "a third piece waits");
        s.add_have(0);
        assert!(matches!(s.next_request(0), Action::Request(_)), "room again");
    }
}
