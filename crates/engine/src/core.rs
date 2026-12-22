//! Per-torrent engine internals. See the crate root for the module map.

use underpass_disk::{DiskClient, DiskError, Geometry, PieceAssembler, PieceJob, PieceResult, PieceStore};
use underpass_peer::{Disconnect, Event, Output, PeerConnection, PeerId};

/// A session connection id, shared with `session`.
pub type ConnId = u32;
use underpass_select::Selector;
use underpass_wire::Message;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many extension messages may wait for the session to drain them.
const MAX_QUEUED_EXTENSIONS: usize = 16;

/// The standard block size (16 KiB).
pub const BLOCK_SIZE: u32 = 16 * 1024;

/// What the engine did with an incoming block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOutcome {
    /// Added to a piece that is still incomplete.
    Accepted,
    /// The piece is whole and was handed to the disk worker; the answer
    /// arrives through [`TorrentEngine::poll_disk`].
    Pending { piece: u32 },
    /// The piece completed, verified, and was written to disk.
    Completed { piece: u32 },
    /// The piece completed but failed its hash; it was discarded and must be
    /// re-requested (NFR-23).
    Rejected { piece: u32 },
    /// A duplicate block, which the endgame phase produces legitimately.
    Duplicate,
    /// The piece was already held.
    AlreadyHave,
    /// The block budget is exhausted, so the block was refused (NFR-7, AC-5).
    BudgetRefused,
    /// The block did not fit the piece geometry.
    Malformed,
    /// The piece could not be read or written because a file is missing,
    /// truncated, or the disk rejected the write. The torrent should stop
    /// rather than retry the block or send zeros.
    DiskFault,
}

/// Progress and health for one torrent (FR-13, FR-14).
#[derive(Debug, Clone, Copy, Default)]
pub struct TorrentProgress {
    pub piece_count: u32,
    pub completed_pieces: u32,
    pub downloaded: u64,
    pub uploaded: u64,
    pub connected_peers: u32,
    pub known_peers: u32,
    /// 0.0 to 1.0.
    pub fraction: f32,
    pub is_complete: bool,
    /// Peers at the global or per-torrent limit (FR-26).
    pub at_peer_limit: bool,
}

/// Counters surfaced to the UI and the store (FR-10, §5.4).
#[derive(Debug, Clone, Copy, Default)]
pub struct EngineCounters {
    /// Block payload received from peers, including pieces still assembling.
    pub received: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    pub pieces_completed: u32,
    pub pieces_rejected: u32,
    pub malformed_dropped: u32,
    /// Blocks refused because the budget was exhausted.
    pub budget_refusals: u32,
    /// Times a peer sat on our requests too long and had them taken back.
    pub requests_timed_out: u32,
    /// Addresses banned for sending data that failed its hash
    /// (PLAN-banning.md).
    pub peers_banned: u32,
}

/// A connection plus the state the engine keeps for it.
struct Connection {
    peer: PeerConnection,
    last_active: Instant,
    /// Bytes sent to the peer since the upload rate was last sampled.
    up_bytes: u64,
    /// Our smoothed upload rate to the peer, bytes per second, which the
    /// choker ranks by while seeding.
    up_rate: f64,
    /// Set while this peer is super-seeded: it was told of no pieces when
    /// it connected and learns them a few at a time (BEP 16).
    super_seed: Option<SuperSeed>,
    /// The peer's address, which the blocks it sends are recorded under.
    ip: Option<std::net::IpAddr>,
}

impl Connection {
    fn new(peer: PeerConnection) -> Self {
        Self {
            ip: None,
            peer,
            last_active: Instant::now(),
            up_bytes: 0,
            up_rate: 0.0,
            super_seed: None,
        }
    }
}

/// How many pieces a super-seeded peer is shown at once (BEP 16).
pub const SUPER_SEED_OFFERS: usize = 2;

/// What one super-seeded peer has been shown.
#[derive(Debug, Default)]
struct SuperSeed {
    /// Every piece announced to it, which are the only ones it may ask for.
    revealed: BTreeSet<u32>,
    /// The pieces shown that have not spread yet. One leaves when the peer
    /// or another peer announces it, and the peer is shown another.
    offers: Vec<u32>,
}


/// A fresh revision number, unique across every engine in the process.
fn next_revision() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Per-torrent download and upload state.
#[derive(Default)]
struct PluginPriority {
    /// A plugin's per-torrent piece policy, which takes the place of the
    /// chosen piece order while it is on.
    policy: Option<Arc<dyn underpass_plugin::PiecePolicy>>,
    /// The piece order chosen in the settings (PLAN-picking.md).
    strategy: Option<Arc<dyn underpass_select::PieceStrategy>>,
    tiers: Vec<i8>,
    /// Pieces fetched early within their tier: the first and last pieces of
    /// each wanted file, when that is on. Sorted.
    boosted: Vec<u32>,
}
impl underpass_select::PiecePriority for PluginPriority {
    fn tier(&self, piece: u32) -> i8 {
        self.tiers.get(piece as usize).copied().unwrap_or(0)
    }

    fn priority(&self, piece: u32) -> i64 {
        self.policy.as_ref().map_or(0, |rule| rule.priority(piece))
    }

    fn boost(&self, piece: u32) -> i8 {
        if self.boosted.binary_search(&piece).is_ok() {
            -1
        } else {
            0
        }
    }

    fn rank(&self, view: &underpass_select::PieceView) -> i64 {
        match (&self.policy, &self.strategy) {
            (Some(rule), _) => rule.priority(view.piece),
            (None, Some(strategy)) => strategy.rank(view),
            (None, None) => 0,
        }
    }

    fn is_uniform(&self) -> bool {
        self.policy.is_none()
            && self.tiers.is_empty()
            && self.boosted.is_empty()
            && self.strategy.as_ref().is_none_or(|s| s.is_uniform())
    }
}

pub struct TorrentEngine {
    selector: Selector<PluginPriority>,
    store: Arc<PieceStore>,
    /// The torrent's v1 info hash, which every handshake for it names (BEP 3).
    info_hash: [u8; 20],
    /// A hybrid's v2 swarm hash, which peers may name instead (BEP 52).
    v2_swarm: Option<[u8; 20]>,
    /// The size of the information dictionary, when this client holds it, for
    /// the extension handshake (BEP 9).
    metadata_size: Option<u32>,
    /// The port this client listens on, for new connections' extension
    /// handshakes.
    listen_port: Option<u16>,
    /// Super-seed this torrent while it holds every piece (BEP 16).
    super_seed: bool,
    pex_enabled: bool,
    /// Offer the fast extension (BEP 6) on new connections; the session
    /// keeps it in step with its [`crate::Config`].
    fast_extension: bool,
    /// Each piece's SHA-1, shared with the host's checks and moves.
    /// Each piece's v1 and v2 hashes.
    hashes: underpass_hash::PieceHashes,
    /// Pieces currently being assembled, keyed by piece index.
    assemblers: HashMap<u32, PieceAssembler>,
    /// Who sent each block of a piece being assembled or hashed, by block
    /// index: the last sender, whose copy is in the buffer.
    blame: HashMap<u32, Vec<Option<std::net::IpAddr>>>,
    /// Who sent data that failed its hash, and who is banned for it.
    reputation: crate::reputation::Reputation,
    connections: HashMap<PeerId, Connection>,
    next_peer_id: PeerId,
    local_peer_id: [u8; 20],
    counters: EngineCounters,
    /// Peers known but not connected, by address.
    known: Vec<String>,
    at_peer_limit: bool,
    /// Set when every piece is held, so the engine stops requesting.
    finished: bool,
    /// Set when a hybrid piece matched only one of its two hash sets (FR-3).
    unreconcilable: bool,
    /// `ut_metadata` messages seen since the session last drained them, with
    /// the peer each came from (FR-21). Bounded: a metadata piece is 16 KiB,
    /// so a peer that floods the queue loses its later messages rather than
    /// the client's memory (NFR-25).
    extensions: VecDeque<(underpass_peer::PeerId, u8, Vec<u8>)>,
    /// BEP 52 `hashes` and `hash reject` answers, for a layer exchange above
    /// the engine; bounded as `extensions` is.
    hash_replies: VecDeque<(underpass_peer::PeerId, Message)>,
    /// Each multi-piece file's Merkle tree above its piece layer, by its
    /// `pieces root`, to answer hash requests (BEP 52).
    layer_trees: HashMap<[u8; 32], std::sync::Arc<underpass_hash::LayerTree>>,
    /// Peer block requests awaiting an answer, drained by the session.
    /// Each peer's unanswered requests, in arrival order, as coordinates
    /// only. The block is read from disk when the connection can take it,
    /// not when it is asked for, so a peer's backlog costs a few bytes a
    /// request rather than a 16 KiB block each (NFR-7).
    uploads: HashMap<PeerId, std::collections::VecDeque<(u32, u32, u32)>>,
    /// See [`have_revision`](Self::have_revision).
    have_revision: u64,
    /// Pieces verified since the session last announced them (BEP 3).
    newly_completed: Vec<u32>,
    /// Who we upload to (BEP 3).
    choker: Option<Box<dyn underpass_plugin::ChokePolicy>>,
    /// When upload rates were last sampled for the choker.
    rates_sampled: Instant,
    /// Set once uploading is stopped for good, at the ratio limit: the
    /// choker would otherwise unchoke peers again.
    uploads_stopped: bool,
    /// The first disk failure since the session last took it. Later failures
    /// in the same tick keep this text.
    disk_fault: Option<String>,
    /// The disk worker, or `None` to hash and write inline (tests).
    disk: Option<DiskClient>,
    /// Pieces handed to the worker and not yet answered: not requested again
    /// and not announced.
    pending: BTreeSet<u32>,
    /// Pieces written by the worker but not yet reported durable.
    unsynced: BTreeSet<u32>,
    /// Pieces durable on disk since the caller last took them, to record in
    /// the database.
    durable: Vec<u32>,
    /// Every piece verified and durable on disk (FR-31): what a re-verify
    /// checks, a move carries and the database records. A piece written but
    /// not yet synced is held, but not stored.
    stored: Vec<bool>,
    /// Bytes of upload blocks each peer has waiting on the disk worker, so
    /// the session counts them against the connection's send room.
    reading: HashMap<PeerId, usize>,
    /// Upload blocks read and not yet queued to their connection.
    read_blocks: Vec<(PeerId, Message)>,
}

/// How long [`TorrentEngine::settle_disk`] waits by default.
pub const DISK_SETTLE: Duration = Duration::from_secs(5);

impl TorrentEngine {
    /// Create an engine for a torrent whose data lives in `store`.
    pub fn new(
        store: Arc<PieceStore>,
        geometry: &Geometry,
        info_hash: [u8; 20],
        v1_hashes: Vec<[u8; 20]>,
        local_peer_id: [u8; 20],
    ) -> Self {
        use underpass_core::FilePriority;

        let mut selector = Selector::new(geometry.piece_count, geometry.piece_length)
            .with_priority(PluginPriority::default())
            .with_block_size(BLOCK_SIZE)
            .with_total_length(geometry.total_length)
            .with_short_pieces(short_pieces(geometry))
            .with_pipeline_depth(underpass_peer::MAX_REQUEST_DEPTH);
        if store.priorities().iter().any(|p| *p != FilePriority::Normal) {
            const SKIPPED: i8 = 2;
            let mut tiers = vec![SKIPPED; geometry.piece_count as usize];
            let piece_length = u64::from(geometry.piece_length);
            for (i, file) in geometry.files().iter().enumerate() {
                if file.length == 0 {
                    continue;
                }
                let tier = match store.priorities().get(i).copied().unwrap_or_default() {
                    FilePriority::High => -1,
                    FilePriority::Normal => 0,
                    FilePriority::Low => 1,
                    FilePriority::DoNotDownload => continue,
                };
                let start = (file.offset / piece_length) as usize;
                let end = file.end().div_ceil(piece_length) as usize;
                // A shared piece inherits its highest selected file priority.
                for piece_tier in &mut tiers[start..end] {
                    *piece_tier = (*piece_tier).min(tier);
                }
            }
            if tiers.contains(&SKIPPED) {
                selector.set_wanted(tiers.iter().map(|&tier| tier != SKIPPED).collect());
            }
            let mut wanted_tiers = tiers.iter().copied().filter(|&tier| tier != SKIPPED);
            if wanted_tiers.next().is_some_and(|first| wanted_tiers.any(|tier| tier != first)) {
                selector.set_priority(PluginPriority { tiers, ..Default::default() });
            }
        }
        let finished = selector.is_complete();
        Self {
            selector,
            store,
            info_hash,
            v2_swarm: None,
            metadata_size: None,
            listen_port: None,
            super_seed: false,
            pex_enabled: true,
            hashes: underpass_hash::PieceHashes::v1_only(geometry.piece_length, v1_hashes),
            fast_extension: true,
            assemblers: HashMap::new(),
            blame: HashMap::new(),
            reputation: Default::default(),
            connections: HashMap::new(),
            next_peer_id: 0,
            local_peer_id,
            counters: EngineCounters::default(),
            known: Vec::new(),
            at_peer_limit: false,
            finished,
            unreconcilable: false,
            extensions: VecDeque::new(),
            hash_replies: VecDeque::new(),
            layer_trees: HashMap::new(),
            uploads: HashMap::new(),
            newly_completed: Vec::new(),
            have_revision: next_revision(),
            choker: crate::choke::default_policy(),
            rates_sampled: Instant::now(),
            uploads_stopped: false,
            disk_fault: None,
            disk: underpass_disk::worker::global_client(),
            pending: BTreeSet::new(),
            unsynced: BTreeSet::new(),
            durable: Vec::new(),
            stored: vec![false; geometry.piece_count as usize],
            reading: HashMap::new(),
            read_blocks: Vec::new(),
        }
    }

    /// Use `disk` for finished pieces, or hash and write inline with `None`.
    pub fn set_disk(&mut self, disk: Option<DiskClient>) {
        self.disk = disk;
    }

    /// Pieces handed to the disk worker and not yet answered.
    pub fn pending_pieces(&self) -> usize {
        self.pending.len()
    }

    /// Bytes still to be written: every wanted piece not yet held (FR-63).
    pub fn bytes_left_to_write(&self) -> u64 {
        (0..self.piece_count())
            .filter(|&p| self.selector.is_wanted(p) && !self.selector.has_piece(p))
            .map(|p| u64::from(self.store.geometry().piece_size(p)))
            .sum()
    }

    /// The volume's free space, from the download folder (FR-63).
    pub fn free_space(&self) -> Option<u64> {
        self.store.free_space()
    }

    /// Take the pieces now durable on disk, to record as held (FR-28). A
    /// piece is announced to peers once written, but recorded only once
    /// synced, so a power cut cannot leave a record of data never written.
    pub fn take_durable(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.durable)
    }

    /// Every piece verified and durable on disk, by index.
    pub fn stored(&self) -> &[bool] {
        &self.stored
    }

    fn mark_stored(&mut self, piece: u32) {
        if let Some(slot) = self.stored.get_mut(piece as usize) {
            *slot = true;
        }
    }

    fn set_stored(&mut self, present: &[bool]) {
        let n = self.stored.len();
        self.stored.clear();
        self.stored.extend(present.iter().copied().chain(std::iter::repeat(false)).take(n));
    }

    /// Apply every answer the disk worker has sent. True when there was one.
    pub fn poll_disk(&mut self) -> bool {
        let mut any = false;
        while let Some(answer) = self.disk.as_ref().and_then(|d| d.try_answer()) {
            self.on_piece_result(answer);
            any = true;
        }
        any
    }

    /// Wait up to `timeout` for the worker to finish and sync this torrent's
    /// pieces, then apply the answers. True when nothing is left
    /// outstanding. Called before the torrent's files are moved, checked or
    /// closed, and at exit.
    pub fn settle_disk(&mut self, timeout: Duration) -> bool {
        if self.pending.is_empty() && self.unsynced.is_empty() {
            return true;
        }
        let drained = self.disk.as_ref().is_none_or(|d| d.drain(timeout));
        self.poll_disk();
        drained && self.pending.is_empty() && self.unsynced.is_empty()
    }

    /// Apply the worker's answer for a piece (or a durability report).
    pub fn on_piece_result(&mut self, answer: PieceResult) -> BlockOutcome {
        match answer {
            PieceResult::Verified { piece, length, unreconcilable, block_hashes } => {
                if !self.pending.remove(&piece) {
                    return BlockOutcome::Duplicate;
                }
                self.blame.remove(&piece);
                // A passing copy of a piece that failed before shows which
                // sender's block was wrong.
                self.reputation.on_verified(piece, block_hashes.as_deref());
                if unreconcilable {
                    // A hybrid piece matching only one hash set means the
                    // torrent's two hash sets disagree (FR-3). The bytes are
                    // still written, but the torrent is flagged.
                    self.unreconcilable = true;
                }
                self.have_changed();
                self.selector.add_have(piece);
                self.counters.downloaded += length;
                self.counters.pieces_completed += 1;
                // Announced to peers on the next tick (BEP 3).
                self.newly_completed.push(piece);
                if self.disk.is_some() {
                    self.unsynced.insert(piece);
                } else {
                    // Without a worker (tests, or a disk thread that could
                    // not start) there is no batched sync, so a written piece
                    // counts as durable at once, as before the worker. An
                    // unclean exit still re-verifies it (NFR-22).
                    self.durable.push(piece);
                    self.mark_stored(piece);
                }
                if self.selector.is_complete() {
                    self.finished = true;
                }
                BlockOutcome::Completed { piece }
            }
            PieceResult::Rejected { piece, block_hashes } => {
                if !self.pending.remove(&piece) {
                    return BlockOutcome::Duplicate;
                }
                let senders = self.blame.remove(&piece).unwrap_or_default();
                self.reputation.on_rejected(piece, &senders, block_hashes);
                // Bad hash: drop the piece so it is re-requested (NFR-23).
                self.have_changed();
                self.selector.remove_have(piece);
                self.counters.pieces_rejected += 1;
                BlockOutcome::Rejected { piece }
            }
            PieceResult::DiskFault { piece, reason } => {
                if !self.pending.remove(&piece) {
                    return BlockOutcome::Duplicate;
                }
                self.blame.remove(&piece);
                // Disk full, a read-only file, or a file that vanished. Stop;
                // do not count it as a bad block and ask for it forever.
                self.selector.reset_piece_blocks(piece);
                self.note_disk_fault(reason);
                BlockOutcome::DiskFault
            }
            PieceResult::Durable { pieces } => {
                for &piece in &pieces {
                    self.unsynced.remove(&piece);
                    self.mark_stored(piece);
                }
                self.durable.extend(pieces);
                BlockOutcome::Accepted
            }
            PieceResult::SyncFault { reason } => {
                // The worker has dropped the pieces that sync covered: they
                // will never be reported durable, so they stay unrecorded and
                // are fetched or re-verified on the next start.
                self.unsynced.clear();
                self.note_disk_fault(reason);
                BlockOutcome::DiskFault
            }
            PieceResult::Block { peer, piece, begin, length, data } => {
                if let Some(bytes) = self.reading.get_mut(&peer) {
                    *bytes = bytes.saturating_sub(length as usize);
                    if *bytes == 0 {
                        self.reading.remove(&peer);
                    }
                }
                match data {
                    Ok(block) => self.read_done(peer, piece, begin, block),
                    // A file that vanished or was refused stops the torrent
                    // rather than upload zeros.
                    Err(reason) => self.note_disk_fault(reason),
                }
                BlockOutcome::Accepted
            }
        }
    }

    /// A block read for `peer`: counted, and queued for its connection
    /// unless it has gone.
    fn read_done(&mut self, peer: PeerId, piece: u32, begin: u32, block: Vec<u8>) {
        let Some(conn) = self.connections.get_mut(&peer) else {
            return;
        };
        conn.up_bytes += block.len() as u64;
        self.counters.uploaded += block.len() as u64;
        self.read_blocks.push((peer, Message::Piece { index: piece, begin, block }));
    }

    /// True when upload blocks are read on the disk worker, so the session
    /// starts reads with [`start_upload_read`](Self::start_upload_read) and
    /// takes them with [`take_read_blocks`](Self::take_read_blocks).
    pub fn reads_on_worker(&self) -> bool {
        self.disk.is_some()
    }

    /// Bytes of `peer`'s upload blocks still being read.
    pub fn reading_bytes(&self, peer: PeerId) -> usize {
        self.reading.get(&peer).copied().unwrap_or(0)
    }

    /// Start reading `peer`'s oldest request on the disk worker. Returns its
    /// length, or `None` when nothing is left to read. A request for a piece
    /// no longer held is skipped.
    pub fn start_upload_read(&mut self, peer: PeerId) -> Option<u32> {
        loop {
            let queue = self.uploads.get_mut(&peer)?;
            let Some((piece, begin, length)) = queue.pop_front() else {
                self.uploads.remove(&peer);
                return None;
            };
            if let Some(conn) = self.connections.get_mut(&peer) {
                conn.peer.upload_served(piece, begin);
            }
            if self.disk_fault.is_some() || !self.selector.has_piece(piece) {
                continue;
            }
            let job = underpass_disk::ReadJob { store: self.store.clone(), peer, piece, begin, length };
            *self.reading.entry(peer).or_insert(0) += length as usize;
            let submitted = match &self.disk {
                Some(disk) => disk.read(job),
                None => Err(job),
            };
            if let Err(job) = submitted {
                // The worker has gone: read here instead.
                self.disk = None;
                let answer = job.read();
                self.on_piece_result(answer);
            }
            return Some(length);
        }
    }

    /// Upload blocks read since the last call, for their connections.
    pub fn take_read_blocks(&mut self) -> Vec<(PeerId, Message)> {
        std::mem::take(&mut self.read_blocks)
    }

    fn note_disk_fault(&mut self, reason: String) {
        if self.disk_fault.is_none() {
            self.disk_fault = Some(reason);
        }
    }

    /// The disk failure recorded since the last call, if a file disappeared
    /// or a write was rejected.
    pub fn take_disk_fault(&mut self) -> Option<String> {
        self.disk_fault.take()
    }

    /// Check the next batch of files that already hold verified bytes.
    pub fn probe_stored_data(&mut self, batch: usize) -> Result<(), String> {
        self.probe_stored(batch, false)
    }

    /// Check every file that already holds verified bytes, from the first.
    pub fn probe_all_stored_data(&mut self) -> Result<(), String> {
        self.probe_stored(usize::MAX, true)
    }

    fn probe_stored(&self, batch: usize, from_start: bool) -> Result<(), String> {
        let has_any = self.completed_pieces() > 0;
        let store = &self.store;
        let selector = &self.selector;
        store
            .probe_have(has_any, |p| selector.has_piece(p), batch, from_start)
            .map_err(|e| e.to_string())
    }

    pub fn set_piece_policy(&mut self,policy:Option<std::sync::Arc<dyn underpass_plugin::PiecePolicy>>){
        self.selector.priority_rule_mut().policy = policy;
    }
    /// Pick pieces by the order `factory` builds and the random and
    /// availability options in `settings` (PLAN-picking.md). `seed` fixes
    /// this torrent's random order.
    pub fn set_picking(
        &mut self,
        factory: &dyn underpass_select::StrategyFactory,
        settings: &underpass_core::PickerSettings,
        seed: u64,
    ) {
        let geometry = self.store.geometry();
        let files: Vec<(u64, u64)> = geometry.files().iter().map(|f| (f.offset, f.length)).collect();
        let layout = underpass_select::TorrentLayout {
            piece_count: geometry.piece_count,
            piece_length: geometry.piece_length,
            total_length: geometry.total_length,
            files: &files,
        };
        let boosted = if settings.first_last {
            let priorities = self.store.priorities();
            underpass_select::strategy::first_last_pieces(geometry.piece_length, &files, |i| {
                priorities.get(i).is_none_or(|p| p.wanted())
            })
        } else {
            Vec::new()
        };
        let rule = self.selector.priority_rule_mut();
        rule.strategy = Some(factory.build(&layout, settings));
        rule.boosted = boosted;
        self.selector.set_pick_options(underpass_select::PickOptions {
            random_first: settings.random_first,
            random_ties: settings.random_ties,
            seed,
            speed_classes: settings.speed_classes,
        });
        self.selector.set_exact_availability(settings.exact_availability);
        self.selector.set_stream(settings.stream.then_some(settings.read_ahead));
        self.super_seed = settings.super_seed;
    }

    /// True while the torrent super-seeds: it is set to and holds every
    /// piece (BEP 16). Peers that connect now are shown pieces a few at a
    /// time; those already connected know what we hold.
    pub fn super_seeding(&self) -> bool {
        let count = self.selector.piece_count();
        self.super_seed && count > 0 && self.selector.have_count() == count
    }

    /// True when `peer` is being super-seeded, so it must not be sent our
    /// bitfield.
    pub fn hides_pieces_from(&self, peer: PeerId) -> bool {
        self.connections.get(&peer).is_some_and(|c| c.super_seed.is_some())
    }

    /// Whether `peer` may be sent `piece`: a super-seeded peer only gets
    /// what it was shown.
    fn may_serve(&self, peer: PeerId, piece: u32) -> bool {
        self.connections
            .get(&peer)
            .and_then(|c| c.super_seed.as_ref())
            .is_none_or(|s| s.revealed.contains(&piece))
    }

    /// Show super-seeded peers their next pieces, returning the `have`s to
    /// send. A peer is shown pieces up to [`SUPER_SEED_OFFERS`] at a time,
    /// the least common first (counting what is already on show to
    /// others), once its bitfield is in; a shown piece makes room for
    /// another when the peer or any other peer announces it.
    ///
    /// When super-seeding ends, by the setting or by a piece failing a
    /// recheck, each such peer is told of every piece it was not shown.
    pub fn poll_super_seed(&mut self) -> Vec<(PeerId, Message)> {
        let mut out = Vec::new();
        let count = self.selector.piece_count();
        if !self.super_seeding() {
            for (&peer, conn) in &mut self.connections {
                if let Some(state) = conn.super_seed.take() {
                    out.extend(
                        (0..count)
                            .filter(|p| self.selector.has_piece(*p) && !state.revealed.contains(p))
                            .map(|index| (peer, Message::Have { index })),
                    );
                }
            }
            return out;
        }
        let mut on_show: HashMap<u32, u32> = HashMap::new();
        for conn in self.connections.values() {
            for p in conn.super_seed.iter().flat_map(|s| &s.offers) {
                *on_show.entry(*p).or_default() += 1;
            }
        }
        let mut peers: Vec<PeerId> = self
            .connections
            .iter()
            .filter(|(_, c)| c.super_seed.is_some())
            .map(|(p, _)| *p)
            .collect();
        peers.sort_unstable();
        for peer in peers {
            let Some(conn) = self.connections.get_mut(&peer) else { continue };
            if !conn.peer.session().have_bitfield() {
                continue;
            }
            let bits = conn.peer.session().remote_bitfield();
            let Some(state) = conn.super_seed.as_mut() else { continue };
            let has = |p: u32| underpass_wire::bitfield_has(bits, count, p);
            state.offers.retain(|p| !has(*p));
            while state.offers.len() < SUPER_SEED_OFFERS {
                let next = (0..count)
                    .filter(|p| !has(*p) && !state.revealed.contains(p))
                    .min_by_key(|p| {
                        let shown = on_show.get(p).copied().unwrap_or(0);
                        // The spread of piece numbers breaks ties, so
                        // peers that connect together get different pieces.
                        let spread = (p ^ peer).wrapping_mul(0x9E37_79B1);
                        (self.selector.availability(*p) + shown, spread)
                    });
                let Some(index) = next else { break };
                state.offers.push(index);
                state.revealed.insert(index);
                *on_show.entry(index).or_default() += 1;
                out.push((peer, Message::Have { index }));
            }
        }
        out
    }

    /// A peer announced `piece`: it no longer needs showing to anyone
    /// super-seeded, since it has spread (BEP 16).
    fn super_seed_spread(&mut self, piece: u32) {
        for conn in self.connections.values_mut() {
            if let Some(state) = conn.super_seed.as_mut() {
                state.offers.retain(|p| *p != piece);
            }
        }
    }

    /// Want `piece` within `within` from now, or no longer (`None`).
    pub fn set_piece_deadline(&mut self, piece: u32, within: Option<std::time::Duration>) {
        self.selector.set_piece_deadline(piece, within.map(|d| Instant::now() + d));
    }

    pub fn set_policies(&mut self, piece: Option<std::sync::Arc<dyn underpass_plugin::PiecePolicy>>, choke: Option<underpass_plugin::ChokeFactory>) {
        self.set_piece_policy(piece);
        self.choker = choke.map(|factory| factory());
    }

    /// Offer the fast extension on connections made from now on.
    /// Connections that are already up keep what they negotiated.
    pub fn set_fast_extension(&mut self, on: bool) {
        self.fast_extension = on;
    }

    /// Each piece's SHA-1, which a re-verify or a move checks against.
    pub fn v1_hashes(&self) -> &std::sync::Arc<[[u8; 20]]> {
        &self.hashes.v1
    }

    /// Every hash the pieces are checked against, v1 and v2.
    pub fn hashes(&self) -> &underpass_hash::PieceHashes {
        &self.hashes
    }

    /// Give the pieces' v2 hashes (BEP 52): a v2-only torrent's only ones, or
    /// a hybrid's second set. The handshake then carries the v2 bit.
    pub fn with_v2_hashes(mut self, v2: Vec<Option<underpass_hash::V2Piece>>) -> Self {
        self.hashes = underpass_hash::PieceHashes::new(self.hashes.piece_length, self.hashes.v1.to_vec(), v2);
        self.layer_trees = layer_trees(self.store.geometry(), &self.hashes);
        self
    }

    /// The oldest queued `hashes` or `hash reject`, with the peer that sent
    /// it (BEP 52).
    pub fn take_hash_reply(&mut self) -> Option<(underpass_peer::PeerId, Message)> {
        self.hash_replies.pop_front()
    }

    /// Peers that set BEP 52's v2 bit, which may answer hash requests.
    pub fn v2_peers(&self) -> Vec<underpass_peer::PeerId> {
        self.connections.iter().filter(|(_, c)| c.peer.supports_v2()).map(|(id, _)| *id).collect()
    }

    /// Answer a hash request from the files' trees: the hashes and their
    /// proof, or a reject for a file, layer or span this torrent cannot give.
    fn answer_hash_request(&self, span: underpass_wire::HashSpan) -> Message {
        let answer = self
            .layer_trees
            .get(&span.root)
            .filter(|tree| span.base_layer == tree.base_layer())
            .and_then(|tree| tree.answer(span.index, span.length, span.proof_layers));
        match answer {
            Some(hashes) => Message::Hashes { span, hashes },
            None => Message::HashReject(span),
        }
    }

    /// The reserved bytes of this torrent's handshake.
    pub fn local_reserved(&self, fast: bool) -> [u8; 8] {
        underpass_wire::local_reserved_for(fast, !self.hashes.v2.is_empty())
    }

    pub fn piece_count(&self) -> u32 {
        self.selector.piece_count()
    }

    /// The torrent's info hash, which its handshakes and inbound routing use.
    pub fn info_hash(&self) -> [u8; 20] {
        self.info_hash
    }

    /// A hybrid's v2 swarm hash, if it is in that swarm too.
    pub fn v2_swarm(&self) -> Option<[u8; 20]> {
        self.v2_swarm
    }

    /// Join a hybrid's v2 swarm as well: peers naming that hash are taken
    /// (BEP 52). The torrent's own hash is ignored here.
    pub fn set_v2_swarm(&mut self, hash: Option<[u8; 20]>) {
        self.v2_swarm = hash.filter(|h| *h != self.info_hash);
    }

    pub fn piece_length(&self) -> u32 {
        self.store.geometry().piece_length
    }

    pub fn is_complete(&self) -> bool {
        self.finished
    }

    pub fn is_full_complete(&self) -> bool {
        self.piece_count() > 0 && self.completed_pieces() == self.piece_count()
    }

    /// True when a hybrid torrent's two hash sets disagreed (FR-3).
    pub fn is_unreconcilable(&self) -> bool {
        self.unreconcilable
    }

    /// The oldest queued extension message, with the peer it came from. A
    /// magnet's metadata exchange consumes these (FR-21).
    pub fn take_extension(&mut self) -> Option<(underpass_peer::PeerId, u8, Vec<u8>)> {
        self.extensions.pop_front()
    }

    /// Peers that offered `ut_metadata`: the id each wants used, and the size
    /// of the metadata it holds when it announced one (BEP 9, FR-21).
    pub fn metadata_peers(&self) -> Vec<(underpass_peer::PeerId, u8, Option<u32>)> {
        self.connections
            .iter()
            .filter_map(|(id, conn)| {
                conn.peer
                    .metadata_id()
                    .map(|ext| (*id, ext, conn.peer.peer_metadata_size()))
            })
            .collect()
    }

    /// Peers that offered `ut_pex`, with the id each wants used (BEP 10, FR-18).
    pub fn pex_peers(&self) -> Vec<(underpass_peer::PeerId, u8)> {
        self.connections
            .iter()
            .filter_map(|(id, conn)| conn.peer.pex_id().map(|ext| (*id, ext)))
            .collect()
    }

    /// The ids of the peers currently connected, so a caller can tell which of
    /// them are still there (FR-26).
    pub fn live_peer_ids(&self) -> Vec<underpass_peer::PeerId> {
        self.connections.keys().copied().collect()
    }

    pub(crate) fn peer_rates(&self, id: underpass_peer::PeerId) -> Option<(u64, u64)> {
        let connection = self.connections.get(&id)?;
        Some((connection.peer.session().down_rate() as u64, connection.up_rate as u64))
    }

    pub fn counters(&self) -> EngineCounters {
        self.counters
    }

    pub(crate) fn set_counters(&mut self, counters: EngineCounters) {
        self.counters = counters;
    }

    pub fn completed_pieces(&self) -> u32 {
        self.selector.have_count()
    }

    /// A number that changes whenever the set of held pieces does, and is
    /// never shared with another engine, so a view built from the piece
    /// states can be kept until it differs.
    pub fn have_revision(&self) -> u64 {
        self.have_revision
    }

    fn have_changed(&mut self) {
        self.have_revision = next_revision();
    }

    /// Every piece's state, borrowed, for the UI's piece map (FR-37).
    pub fn piece_states(&self) -> &[bool] {
        self.selector.have_flags()
    }

    /// Per-file progress, derived from piece state and the torrent's geometry
    /// (FR-53).
    ///
    /// This is recomputed rather than maintained, because it is a pure function
    /// of state the selector already keeps. That costs O(pieces covering a file)
    /// per file, which is bounded by the file's own span, and avoids a second
    /// piece of bookkeeping that could drift from the selector's.
    pub fn file_progress(&self) -> Vec<underpass_select::FileProgress> {
        let geometry = self.store.geometry();
        let spans: Vec<(u64, u64)> = geometry
            .files()
            .iter()
            .map(|f| (f.offset, f.length))
            .collect();
        underpass_select::file_progress(&spans, geometry.piece_length, self.selector.have_flags())
    }

    /// Block progress within `piece`, as `(held, total)`, for the piece map's
    /// detail row on a piece that is still arriving.
    pub fn piece_block_progress(&self, piece: u32) -> (u32, u32) {
        let total = self.store.geometry().total_length;
        self.selector.piece_block_progress(piece, total)
    }

    /// The pieces currently being assembled, which are the ones worth showing
    /// block detail for.
    pub fn active_pieces(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.assemblers.keys().copied().collect();
        v.sort_unstable();
        v
    }

    pub fn connected_peers(&self) -> u32 {
        self.connections.len() as u32
    }

    pub fn has_piece(&self, piece: u32) -> bool {
        self.selector.has_piece(piece)
    }

    /// Mark pieces as already held, as after loading a resumed session.
    pub fn seed_have(&mut self, present: &[bool]) {
        self.have_changed();
        for (i, p) in present.iter().enumerate() {
            if *p {
                self.mark_stored(i as u32);
                self.selector.add_have(i as u32);
            }
        }
        if self.selector.is_complete() {
            self.finished = true;
        }
    }

    /// Make the held set exactly `present`: pieces marked are held, and
    /// pieces not marked are dropped so they are fetched again.
    ///
    /// [`seed_have`](Self::seed_have) only adds, so a piece a re-verify found
    /// bad stayed held and was never downloaded again (NFR-23).
    pub fn set_have_exact(&mut self, present: &[bool]) {
        self.set_stored(present);
        self.have_changed();
        for (i, p) in present.iter().enumerate() {
            let piece = i as u32;
            match (*p, self.selector.has_piece(piece)) {
                (true, false) => self.selector.add_have(piece),
                (false, true) => self.selector.remove_have(piece),
                _ => {}
            }
        }
        self.finished = self.selector.is_complete();
    }

    /// Record a peer address as a known source (FR-25).
    pub fn add_known_peer(&mut self, addr: &str) {
        if !self.known.iter().any(|a| a == addr) {
            self.known.push(addr.to_string());
        }
    }

    pub fn known_peers(&self) -> &[String] {
        &self.known
    }

    /// Set whether the global peer limit is currently reached (FR-26).
    pub fn set_at_peer_limit(&mut self, at_limit: bool) {
        self.at_peer_limit = at_limit;
    }

    /// Build a session for a new connection. The caller performs the handshake
    /// and calls [`TorrentEngine::add_connection`] with the result.
    pub fn new_connection(&mut self) -> PeerConnection {
        let id = self.next_peer_id;
        self.next_peer_id += 1;
        let reserved = self.local_reserved(self.fast_extension);
        let mut conn = PeerConnection::new(id, self.local_peer_id, self.info_hash, [0; 20], reserved);
        conn.also_accept(self.v2_swarm);
        conn.set_listen_port(self.listen_port);
        // A torrent whose metadata this client holds can serve it to peers
        // (BEP 9), and its handshake says how big it is.
        conn.pex_enabled = self.pex_enabled;
        conn.set_metadata_size(self.metadata_size);
        conn
    }

    /// Tell the engine how large the metadata is, so its handshakes advertise
    /// it (FR-21).
    pub fn set_pex_enabled(&mut self, enabled: bool) { self.pex_enabled = enabled; }

    pub fn set_metadata_size(&mut self, size: Option<u32>) {
        self.metadata_size = size;
    }

    /// The port this client listens on, which new connections announce in
    /// their extension handshake (BEP 10 `p`).
    pub fn set_listen_port(&mut self, port: Option<u16>) {
        self.listen_port = port;
    }

    /// The port `peer` said it listens on, once it has said so.
    pub fn peer_listen_port(&self, peer: PeerId) -> Option<u16> {
        self.connections.get(&peer)?.peer.peer_listen_port()
    }

    /// Let an IPv4 peer fetch BEP 6's allowed-fast pieces that we hold even
    /// while we choke it, returning the messages to send. Nothing without
    /// the fast extension, or before we hold any of those pieces.
    pub fn grant_allowed_fast(&mut self, peer: PeerId, ip: std::net::Ipv4Addr) -> Vec<Message> {
        let set = underpass_wire::allowed_fast_set(
            underpass_wire::ALLOWED_FAST_COUNT,
            ip,
            &self.info_hash,
            self.selector.piece_count(),
        );
        let selector = &self.selector;
        match self.connections.get_mut(&peer) {
            Some(conn) => conn
                .peer
                .grant_allowed_fast(set.into_iter().filter(|p| selector.has_piece(*p))),
            None => Vec::new(),
        }
    }

    /// Attach a handshaken connection, returning its engine peer id.
    ///
    /// This also runs the opening exchange — bitfield, unchoke, interested —
    /// and returns the messages the session must write. Without it a
    /// connection stays silent forever: the peer never learns what we hold and
    /// the scheduler never learns what it holds (FR-15).
    pub fn add_connection(&mut self, mut peer: PeerConnection) -> (PeerId, Vec<Message>) {
        let id = peer.peer();
        let super_seed = self.super_seeding() && peer.phase() == underpass_peer::Phase::Ready;
        peer.hide_pieces = super_seed;
        let out = peer.activate(&mut self.selector).to_send;
        let mut conn = Connection::new(peer);
        if super_seed {
            conn.super_seed = Some(SuperSeed::default());
        }
        self.connections.insert(id, conn);
        (id, out)
    }

    /// Drive a message from one peer: update the selector, route any block,
    /// and return the messages to send back.
    pub fn on_peer_message(
        &mut self,
        peer: PeerId,
        msg: Message,
    ) -> (Vec<Message>, Option<Disconnect>) {
        let Some(conn) = self.connections.get_mut(&peer) else {
            return (Vec::new(), None);
        };
        conn.last_active = Instant::now();
        let announced = match msg {
            Message::Have { index } => Some(index),
            _ => None,
        };
        let out: Output = conn.peer.on_message(msg, &mut self.selector);
        let close = out.close;
        let mut to_send = out.to_send;
        let fast = conn.peer.supports_fast();

        // Route the events, then keep any extension for the caller. The events
        // are consumed here because routing a block may complete a piece.
        let mut extension: Option<(underpass_peer::PeerId, u8, Vec<u8>)> = None;
        let mut uploads: Vec<(u32, u32, u32)> = Vec::new();
        let mut cancelled: Vec<(u32, u32)> = Vec::new();
        for ev in out.events {
            match ev {
                Event::BlockReceived { piece, begin, data } => {
                    self.counters.received += data.len() as u64;
                    self.route_block_from(Some(peer), piece, begin, &data);
                }
                Event::BlockRequested {
                    piece,
                    begin,
                    length,
                } => {
                    // Only a piece we actually hold can be served; a request
                    // for anything else is simply ignored, which is what the
                    // protocol expects (FR-15, D-12).
                    if self.selector.has_piece(piece) && self.may_serve(peer, piece) && length > 0 {
                        uploads.push((piece, begin, length));
                    } else {
                        cancelled.push((piece, begin));
                        // With the fast extension every request is answered
                        // (BEP 6).
                        if fast {
                            to_send.push(Message::RejectRequest { index: piece, begin, length });
                        }
                    }
                }
                Event::RequestCancelled { piece, begin } => {
                    cancelled.push((piece, begin));
                }
                Event::Hash(Message::HashRequest(span)) => {
                    // Every hash request is answered (BEP 52).
                    to_send.push(self.answer_hash_request(span));
                }
                Event::Hash(reply) => {
                    if self.hash_replies.len() < MAX_QUEUED_EXTENSIONS * 4 {
                        self.hash_replies.push_back((peer, reply));
                    }
                }
                Event::Extended { id, payload } => {
                    // Extension messages belong above the engine: a magnet's
                    // metadata exchange replaces the torrent rather than
                    // feeding it (FR-21).
                    extension = Some((peer, id, payload));
                }
                _ => {}
            }
        }
        if let Some(piece) = announced {
            self.super_seed_spread(piece);
        }
        if let Some(entry) = extension {
            // Dropping the oldest would break a transfer in progress, so the
            // newest is dropped instead when a peer floods the queue.
            if self.extensions.len() < MAX_QUEUED_EXTENSIONS {
                self.extensions.push_back(entry);
            }
        }
        // A request we cannot serve, or one the peer withdrew, no longer
        // counts toward its queue.
        if let Some(conn) = self.connections.get_mut(&peer) {
            for (piece, begin) in &cancelled {
                conn.peer.upload_served(*piece, *begin);
            }
        }
        if !uploads.is_empty() || !cancelled.is_empty() {
            let queue = self.uploads.entry(peer).or_default();
            queue.retain(|(p, b, _)| !cancelled.contains(&(*p, *b)));
            queue.extend(uploads);
            if queue.is_empty() {
                self.uploads.remove(&peer);
            }
        }
        (to_send, close)
    }

    /// The length of `peer`'s oldest unanswered request, so the caller can
    /// make room for the block before it is read.
    pub fn next_upload_len(&self, peer: PeerId) -> Option<u32> {
        self.uploads.get(&peer)?.front().map(|(_, _, len)| *len)
    }

    /// True when `peer` has requests waiting to be answered.
    pub fn has_uploads(&self, peer: PeerId) -> bool {
        self.uploads.get(&peer).is_some_and(|q| !q.is_empty())
    }

    /// Answer `peer`'s oldest request: read its block and build the `piece`
    /// message (FR-15).
    ///
    /// The session calls this only while the connection's send buffer has
    /// room, so blocks are read as fast as the peer takes them and no
    /// faster. A request for a piece we no longer hold is skipped. A read
    /// that fails because a file was deleted or rejected is a disk fault:
    /// nothing is sent, and the torrent stops instead of uploading zeros.
    pub fn next_upload(&mut self, peer: PeerId) -> Option<Message> {
        loop {
            let queue = self.uploads.get_mut(&peer)?;
            let Some((piece, begin, length)) = queue.pop_front() else {
                self.uploads.remove(&peer);
                return None;
            };
            if let Some(conn) = self.connections.get_mut(&peer) {
                conn.peer.upload_served(piece, begin);
            }
            if let Some(block) = self.read_block(piece, begin, length) {
                self.counters.uploaded += block.len() as u64;
                if let Some(conn) = self.connections.get_mut(&peer) {
                    conn.up_bytes += block.len() as u64;
                }
                return Some(Message::Piece {
                    index: piece,
                    begin,
                    block,
                });
            }
        }
    }

    /// Record bytes sent to peers, for the ratio limit and the UI (FR-10).
    pub fn add_uploaded(&mut self, bytes: u64) {
        self.counters.uploaded += bytes;
    }

    /// Take the pieces verified since the last call, for the `have`
    /// announcements the session sends (BEP 3).
    pub fn take_newly_completed(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.newly_completed)
    }

    /// Our have-set, for the bitfield sent to a new peer (BEP 3).
    pub fn own_bitfield(&self) -> Vec<u8> {
        underpass_wire::bitfield(self.piece_count(), |p| self.selector.has_piece(p))
    }

    /// Feed a decoded block into the piece assembler (FR-7).
    pub fn route_block(&mut self, piece: u32, begin: u32, data: &[u8]) -> BlockOutcome {
        self.route_block_from(None, piece, begin, data)
    }

    /// [`route_block`](Self::route_block) for a block `peer` sent, recorded
    /// under its address so a piece that fails can be blamed on its sender
    /// (PLAN-banning.md).
    pub fn route_block_from(&mut self, peer: Option<PeerId>, piece: u32, begin: u32, data: &[u8]) -> BlockOutcome {
        if self.selector.has_piece(piece) {
            return BlockOutcome::AlreadyHave;
        }
        // Whole and with the worker: a late endgame copy changes nothing.
        if self.pending.contains(&piece) {
            return BlockOutcome::Duplicate;
        }
        if piece >= self.piece_count() {
            self.counters.malformed_dropped += 1;
            return BlockOutcome::Malformed;
        }

        if !self.selector.is_wanted(piece) {
            return BlockOutcome::AlreadyHave;
        }
        // Create the assembler on the first block. This is where the budget is
        // enforced: a refused reservation stops the piece from starting
        // rather than growing the process (NFR-7).
        if !self.assemblers.contains_key(&piece) {
            match PieceAssembler::begin(self.store.geometry(), piece, BLOCK_SIZE) {
                Ok(asm) => {
                    self.assemblers.insert(piece, asm);
                }
                Err(DiskError::BudgetExhausted(_)) => {
                    // The block is dropped, so it must be asked for again.
                    self.selector.block_lost(piece, begin);
                    self.counters.budget_refusals += 1;
                    return BlockOutcome::BudgetRefused;
                }
                Err(_) => {
                    self.selector.block_lost(piece, begin);
                    self.counters.malformed_dropped += 1;
                    return BlockOutcome::Malformed;
                }
            }
        }

        let assembler = self.assemblers.get_mut(&piece).expect("just inserted");
        if assembler.add_block(begin, data).is_err() {
            // A block of the wrong length or position is protocol noise, not
            // a hash failure. The buffer goes, so every block of the piece
            // goes back to being requested.
            self.assemblers.remove(&piece);
            self.blame.remove(&piece);
            self.selector.reset_piece_blocks(piece);
            self.counters.malformed_dropped += 1;
            return BlockOutcome::Malformed;
        }
        let complete = assembler.is_complete();
        let blocks = self.store.geometry().piece_size(piece).div_ceil(BLOCK_SIZE) as usize;
        let sender = peer.and_then(|p| self.connections.get(&p)).and_then(|c| c.ip);
        let record = self.blame.entry(piece).or_insert_with(|| vec![None; blocks]);
        if let Some(slot) = record.get_mut((begin / BLOCK_SIZE) as usize) {
            *slot = sender;
        }
        if !complete {
            return BlockOutcome::Accepted;
        }

        // The piece is whole: hand it over to be hashed and written. Until the
        // answer it is pending: its blocks stay received, so nothing asks for
        // it again, and it is not announced.
        let assembler = self.assemblers.remove(&piece).expect("complete piece");
        let needs = {
            let store = &self.store;
            let selector = &self.selector;
            store.verified_needs(piece, self.completed_pieces() > 0, |p| selector.has_piece(p))
        };
        let needs = match needs {
            Ok(needs) => needs,
            Err(e) => {
                self.blame.remove(&piece);
                self.selector.reset_piece_blocks(piece);
                self.note_disk_fault(e.to_string());
                return BlockOutcome::DiskFault;
            }
        };
        // Block hashes cost a second pass over the piece, so they are asked
        // for only where they can decide something: a piece with several
        // senders, or one whose failed copy is waiting for a good one.
        let block_hashes = self.reputation.is_suspect(piece) || {
            let senders: std::collections::HashSet<_> =
                self.blame.get(&piece).into_iter().flatten().flatten().collect();
            senders.len() > 1
        };
        let job = PieceJob {
            store: self.store.clone(),
            assembler,
            v1: self.hashes.v1.get(piece as usize).copied(),
            v2: self.hashes.v2.get(piece as usize).copied().flatten(),
            needs,
            block_hashes,
        };
        self.pending.insert(piece);
        let submitted = match &self.disk {
            Some(disk) => disk.submit(job),
            None => Err(Box::new(job)),
        };
        let job = match submitted {
            Ok(()) => return BlockOutcome::Pending { piece },
            Err(job) => *job,
        };
        // No worker, or it is gone (the client is exiting): do it here, and
        // from now on.
        self.disk = None;
        let answer = underpass_disk::worker::process(job);
        self.on_piece_result(answer)
    }

    /// Choose the next block to request from each connection that may send,
    /// returning the request messages to write.
    ///
    /// Several requests are issued per connection per tick, up to what the
    /// scheduler allows that peer. Issuing one per tick would cap a transfer at
    /// a single block per tick however fast the peer is, which is what turns a
    /// 16 KiB block size into a crawl (FR-15).
    pub fn poll_requests(&mut self) -> Vec<(PeerId, Message)> {
        self.poll_requests_within(None)
    }

    /// [`poll_requests`](Self::poll_requests), asking for at most `budget`
    /// bytes of new blocks, for a download limit (FR-9). `None` is no limit.
    /// Cancels are always returned.
    pub fn poll_requests_within(&mut self, budget: Option<u64>) -> Vec<(PeerId, Message)> {
        if self.disk_fault.is_some() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut budget = budget;
        // Endgame duplicates another peer already delivered: tell the peers
        // still holding them not to send (BEP 3), so the bandwidth goes to
        // blocks still missing.
        for (peer, piece, begin) in self.selector.take_cancels() {
            let length = self
                .selector
                .block_size()
                .min(self.selector.piece_size(piece).saturating_sub(begin));
            if let Some(conn) = self.connections.get_mut(&peer) {
                if let Some(cancel) = conn.peer.withdraw_request(piece, begin, length) {
                    out.push((peer, cancel));
                }
            }
        }
        if self.finished {
            let now = Instant::now();
            for connection in self.connections.values_mut() {
                connection.peer.sample_rate(now);
            }
            return out;
        }
        // Start only as many pieces as the block budget can buffer: those
        // already buffered, plus what the free budget holds (NFR-7).
        let stats = underpass_budget::current().stats(underpass_budget::Pool::Blocks);
        let free = stats.limit_bytes.saturating_sub(stats.live_bytes);
        let piece_length = u64::from(self.store.geometry().piece_length.max(1));
        self.selector
            .set_max_open_pieces(self.assemblers.len() + self.pending.len() + (free / piece_length) as usize);
        let peers: Vec<PeerId> = self.connections.keys().copied().collect();
        self.selector.refresh_stream(Instant::now());
        // Take back what silent peers hold before anyone is asked, so the
        // blocks go to peers that deliver on this same pass.
        let now = Instant::now();
        for peer in &peers {
            if let Some(conn) = self.connections.get_mut(peer) {
                conn.peer.sample_rate(now);
                self.selector.set_peer_rate(conn.peer.peer(), conn.peer.session().down_rate());
                let cancels = conn.peer.expire_requests(now, &mut self.selector);
                if !cancels.is_empty() {
                    self.counters.requests_timed_out += 1;
                }
                out.extend(cancels.into_iter().map(|c| (*peer, c)));
            }
        }
        for peer in peers {
            // Fill this peer's pipeline. The scheduler stops on its own once
            // the peer has as many outstanding blocks as it is allowed.
            while let Some(conn) = self.connections.get_mut(&peer) {
                if budget.is_some_and(|b| b == 0) {
                    return out;
                }
                let Some(req) = conn.peer.next_request(&mut self.selector) else {
                    break;
                };
                if let Some(b) = budget.as_mut() {
                    *b = b.saturating_sub(u64::from(req.length));
                }
                out.push((
                    peer,
                    Message::Request {
                        index: req.piece,
                        begin: req.begin,
                        length: req.length,
                    },
                ));
            }
        }
        out
    }

    /// Read a block for an upload request, if we hold the piece.
    ///
    /// Only the requested span is read. Reading the whole piece for every
    /// 16 KiB request is correct but quadratic: a 256 KiB piece is read and
    /// copied sixteen times, which is what makes seeding a large piece crawl.
    pub fn read_block(&mut self, piece: u32, begin: u32, length: u32) -> Option<Vec<u8>> {
        if self.disk_fault.is_some() || !self.selector.has_piece(piece) {
            return None;
        }
        match self.store.read_span_required(piece, begin, length) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                self.note_disk_fault(e.to_string());
                None
            }
        }
    }

    /// Choke or un-choke a connection from the engine's policy.
    ///
    /// Choking discards the peer's waiting requests (BEP 3).
    pub fn set_choked(&mut self, peer: PeerId, choked: bool) -> Vec<Message> {
        match self.connections.get_mut(&peer) {
            Some(conn) => {
                let out = conn.peer.set_choked(choked).to_send;
                if choked {
                    // Requests for pieces the peer may fetch while choked
                    // stay (BEP 6); the peer layer rejected the rest.
                    let granted = |piece: u32| conn.peer.supports_fast() && conn.peer.granted(piece);
                    if let Some(queue) = self.uploads.get_mut(&peer) {
                        queue.retain(|(piece, _, _)| granted(*piece));
                        if queue.is_empty() {
                            self.uploads.remove(&peer);
                        }
                    }
                }
                out
            }
            None => Vec::new(),
        }
    }

    /// Run the choker: sample upload rates, then choke and unchoke peers as
    /// it decides, returning the messages to send (BEP 3).
    ///
    /// Called every tick; the choker itself keeps to its 10 s and 30 s
    /// rhythm, and only fills a free slot in between.
    pub fn poll_choking(&mut self) -> Vec<(PeerId, Message)> {
        if self.uploads_stopped {
            return Vec::new();
        }
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.rates_sampled).as_secs_f64();
        if elapsed >= 1.0 {
            for conn in self.connections.values_mut() {
                let rate = conn.up_bytes as f64 / elapsed;
                conn.up_rate = conn.up_rate * 0.6 + rate * 0.4;
                conn.up_bytes = 0;
            }
            self.rates_sampled = now;
        }
        let candidates: Vec<crate::choke::Candidate> = self
            .connections
            .iter()
            .map(|(id, conn)| {
                let s = conn.peer.session();
                crate::choke::Candidate {
                    peer: *id,
                    interested: s.peer_interested(),
                    choked: s.we_choked(),
                    down_rate: s.down_rate(),
                    up_rate: conn.up_rate,
                }
            })
            .collect();
        let seeding = self.finished;
        let mut out = Vec::new();
        let decisions = match &mut self.choker {
            Some(policy) => policy.decide(now, &candidates, seeding),
            None => candidates.iter().filter(|c| c.choked == c.interested)
                .map(|c| (c.peer, !c.interested)).collect(),
        };
        for (peer, choke) in decisions {
            out.extend(self.set_choked(peer, choke).into_iter().map(|m| (peer, m)));
        }
        out
    }

    /// Choke every peer and keep them choked, for a torrent that reached its
    /// ratio limit (FR-10). Returns the messages to send.
    pub fn stop_uploading(&mut self) -> Vec<(PeerId, Message)> {
        self.uploads_stopped = true;
        let peers: Vec<PeerId> = self.connections.keys().copied().collect();
        let mut out = Vec::new();
        for peer in peers {
            out.extend(self.set_choked(peer, true).into_iter().map(|m| (peer, m)));
        }
        out
    }

    /// Peers we currently upload to, for the status log.
    pub fn unchoked_count(&self) -> usize {
        self.connections
            .values()
            .filter(|c| !c.peer.session().we_choked())
            .count()
    }

    /// Express interest in a connection's pieces.
    pub fn set_interested(&mut self, peer: PeerId, interested: bool) -> Vec<Message> {
        match self.connections.get_mut(&peer) {
            Some(conn) => conn.peer.set_interested(interested).to_send,
            None => Vec::new(),
        }
    }

    /// Remove a connection, forgetting its state.
    pub fn remove_connection(&mut self, peer: PeerId) {
        self.connections.remove(&peer);
        self.uploads.remove(&peer);
        self.reading.remove(&peer);
        self.read_blocks.retain(|(p, _)| *p != peer);
        self.selector.remove_peer(peer);
    }

    /// Advance every connection's idle clock, dropping any that timed out.
    pub fn tick(
        &mut self,
        elapsed: Duration,
        idle_limit: Duration,
    ) -> Vec<PeerId> {
        let now = Instant::now();
        let mut dropped = Vec::new();
        for (peer, conn) in self.connections.iter_mut() {
            let idle = now.saturating_duration_since(conn.last_active);
            if idle + elapsed > idle_limit {
                conn.peer.tick(elapsed, idle_limit);
                dropped.push(*peer);
            }
        }
        for peer in &dropped {
            self.connections.remove(peer);
            self.selector.remove_peer(*peer);
        }
        dropped
    }

    /// Aggregate progress for the UI (FR-37).
    pub fn progress(&self) -> TorrentProgress {
        let piece_count = self.piece_count();
        let completed = self.selector.have_count();
        let (wanted_held, wanted_count) = self.selector.wanted_progress();
        TorrentProgress {
            piece_count,
            completed_pieces: completed,
            downloaded: self.counters.downloaded,
            uploaded: self.counters.uploaded,
            connected_peers: self.connections.len() as u32,
            known_peers: self.known.len() as u32,
            fraction: if wanted_count == 0 {
                if self.finished { 1.0 } else { 0.0 }
            } else {
                wanted_held as f32 / wanted_count as f32
            },
            is_complete: self.finished,
            at_peer_limit: self.at_peer_limit,
        }
    }

    /// The upload ratio, or `None` when nothing has been downloaded yet.
    pub fn ratio(&self) -> Option<f64> {
        if self.counters.downloaded == 0 {
            None
        } else {
            Some(self.counters.uploaded as f64 / self.counters.downloaded as f64)
        }
    }

    /// Pieces the selector has started: a block requested or received.
    pub fn open_pieces(&self) -> usize {
        self.selector.open_pieces()
    }

    /// Number of pieces currently being assembled.
    pub fn assembling_count(&self) -> usize {
        self.assemblers.len()
    }

    /// Blocks requested but not yet delivered (FR-26).
    pub fn in_flight_count(&self) -> usize {
        self.selector.in_flight_count()
    }

    /// Discard in-progress pieces, e.g. when a torrent is paused.
    pub fn drop_assemblers(&mut self) {
        let pending = &self.pending;
        self.blame.retain(|piece, _| pending.contains(piece));
        self.assemblers.clear();
    }

    /// Record `peer`'s address, which the blocks it sends are blamed on.
    pub fn set_peer_ip(&mut self, peer: PeerId, ip: std::net::IpAddr) {
        if let Some(conn) = self.connections.get_mut(&peer) {
            conn.ip = Some(crate::reputation::ban_key(ip));
        }
    }

    /// Addresses banned since the last call, and why (PLAN-banning.md).
    /// The session closes their connections and refuses them from then on.
    pub fn take_bans(&mut self) -> Vec<(std::net::IpAddr, crate::reputation::BanReason)> {
        let bans = self.reputation.take_bans();
        self.counters.peers_banned += bans.len() as u32;
        bans
    }

    /// Whether `ip` is banned from this torrent.
    pub fn is_banned(&self, ip: std::net::IpAddr) -> bool {
        self.reputation.is_banned(ip)
    }

    /// `ip` misbehaved: broke the protocol, flooded us with requests, or
    /// never answered ours (PLAN-safety.md S6). True when that banned it;
    /// the ban comes out of [`TorrentEngine::take_bans`] like any other.
    pub fn on_misbehaved(&mut self, ip: std::net::IpAddr) -> bool {
        self.reputation.on_misbehaved(ip)
    }

    /// Whether `peer` holds our requests and never answers: they timed out
    /// [`STALL_TIMEOUTS`] times and it has not sent one block.
    pub fn peer_stalled(&self, peer: PeerId) -> bool {
        self.connections.get(&peer).is_some_and(|c| {
            let k = c.peer.session().counters();
            k.requests_timed_out >= STALL_TIMEOUTS && k.blocks_received == 0
        })
    }

    /// The address `peer` connected from, when the session gave it.
    pub fn peer_ip(&self, peer: PeerId) -> Option<std::net::IpAddr> {
        self.connections.get(&peer)?.ip
    }
}

/// Request timeouts, with no block ever received, after which a peer is
/// dropped as one that never answers (PLAN-safety.md S6).
pub const STALL_TIMEOUTS: u32 = 3;

/// The pieces that end before the piece length though they are not the last:
/// in a v2-only torrent's aligned layout, each file's last piece (BEP 52).
fn short_pieces(geometry: &Geometry) -> Vec<(u32, u32)> {
    if !geometry.is_aligned() {
        return Vec::new();
    }
    let last = geometry.piece_count.saturating_sub(1);
    (0..last)
        .map(|i| (i, geometry.piece_size(i)))
        .filter(|&(_, size)| size < geometry.piece_length)
        .collect()
}

/// The Merkle tree of each file longer than one piece, built from its pieces'
/// layer hashes (BEP 52). A file of one piece has no layer to serve.
fn layer_trees(
    geometry: &Geometry,
    hashes: &underpass_hash::PieceHashes,
) -> HashMap<[u8; 32], std::sync::Arc<underpass_hash::LayerTree>> {
    let pl = u64::from(geometry.piece_length);
    let mut trees = HashMap::new();
    for file in geometry.files() {
        if file.length <= pl || file.offset % pl != 0 {
            continue;
        }
        let first = (file.offset / pl) as usize;
        let count = file.length.div_ceil(pl) as usize;
        let layer: Option<Vec<[u8; 32]>> = (first..first + count)
            .map(|i| hashes.v2.get(i).copied().flatten().filter(|p| !p.whole_file).map(|p| p.root))
            .collect();
        if let Some(layer) = layer {
            let tree = underpass_hash::LayerTree::new(geometry.piece_length, &layer);
            trees.insert(tree.root(), std::sync::Arc::new(tree));
        }
    }
    trees
}

