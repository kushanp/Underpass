//! Peer connection state machine, independent of the transport carrying it
//! (FR-15, FR-26).
//!
//! The same logic serves TCP and µTP (FR-16): a transport only moves bytes,
//! while this module owns the handshake, choke/interest state, and request
//! scheduling. Data movement is handed to the engine through [`Event`]s, so the
//! protocol rules are unit-testable without opening a socket and µTP can be
//! added later without touching this file.
#![forbid(unsafe_code)]

use underpass_select::{Action, Selector};
use underpass_wire::{build_handshake, parse_handshake, Handshake, Message};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// The engine's `u32` identifier for one connection.
pub type PeerId = u32;

/// Where a connection is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The transport is open; the handshake has not completed.
    Handshaking,
    /// Handshake exchanged in both directions.
    Ready,
    /// Finished; the transport should close.
    Closed,
}

/// Why a connection ended (FR-14, §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disconnect {
    /// The local side closed cleanly.
    Local,
    /// The remote side closed.
    Remote,
    /// A protocol rule was broken (NFR-26).
    Protocol,
    /// I/O failed.
    Io,
    /// The peer went silent past the idle limit.
    Timeout,
}

impl Disconnect {
    pub fn as_str(self) -> &'static str {
        match self {
            Disconnect::Local => "local",
            Disconnect::Remote => "remote",
            Disconnect::Protocol => "protocol",
            Disconnect::Io => "io",
            Disconnect::Timeout => "timeout",
        }
    }
}

/// Counters for one connection (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerCounters {
    pub downloaded: u64,
    pub uploaded: u64,
    pub blocks_received: u32,
    pub blocks_sent: u32,
    /// Messages that broke a protocol rule and were dropped (NFR-26).
    pub malformed_dropped: u32,
    /// Upload requests withdrawn by the peer with `cancel`.
    pub requests_cancelled: u32,
    /// Times this peer sat on our requests past [`REQUEST_TIMEOUT`] and had
    /// them taken back.
    pub requests_timed_out: u32,
}

/// Something the session observed that the engine must act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A block arrived for a piece we requested. The engine feeds it to the
    /// assembler.
    BlockReceived {
        piece: u32,
        begin: u32,
        data: Vec<u8>,
    },
    /// The peer wants a block. The engine reads the data and replies.
    BlockRequested {
        piece: u32,
        begin: u32,
        length: u32,
    },
    /// The peer withdrew a request.
    RequestCancelled { piece: u32, begin: u32 },
    /// A BEP 10 extension message arrived. `id` is the extension's id and
    /// `payload` is its body, decoded by whichever module owns that extension
    /// (FR-21).
    Extended { id: u8, payload: Vec<u8> },
    /// A BEP 52 hash request, hashes or hash reject, for whoever keeps the
    /// torrent's Merkle trees.
    Hash(Message),
    /// The peer's bitfield arrived or changed.
    BitfieldChanged { pieces: u32 },
    /// The peer choked or un-choked us.
    ChokeChanged { choked: bool },
    /// The peer became interested or uninterested.
    InterestChanged { interested: bool },
    /// A keep-alive arrived.
    KeepAlive,
}

/// The result of driving the session.
#[derive(Debug, Default)]
pub struct Output {
    /// Messages for the transport to write, in order.
    pub to_send: Vec<Message>,
    /// Events for the engine.
    pub events: Vec<Event>,
    /// Set when the connection must close.
    pub close: Option<Disconnect>,
}

impl Output {
    fn with_message(m: Message) -> Self {
        Self {
            to_send: vec![m],
            events: Vec::new(),
            close: None,
        }
    }
}

/// Per-piece upload bookkeeping: how much of a piece the peer has been sent.
#[derive(Debug, Clone, Default)]
struct UploadSlot {
    /// Block offset to length, for requests not yet answered.
    sent: BTreeMap<u32, u32>,
}

/// The most requests one peer may have waiting for an answer (NFR-7).
///
/// Every request used to be remembered for the life of the connection and
/// answered by reading its block straight into the send queue, so a peer
/// asking for a few hundred blocks held that many blocks in memory, and a
/// long seeding connection's record of them only grew. Requests past this
/// many are ignored, which BEP 3 allows: the peer asks again or elsewhere.
/// 250 matches the `reqq` most clients advertise.
pub const MAX_QUEUED_UPLOADS: usize = 250;

/// How long a peer may hold our requests without delivering a block before
/// they are taken back and asked of others.
///
/// A peer that unchokes us and then sends nothing used to keep its blocks
/// until the connection idled out after two minutes, and the pieces those
/// blocks belong to stalled for that long.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a peer whose requests timed out is not asked for anything.
pub const SNUB_PAUSE: Duration = Duration::from_secs(60);
/// The fewest requests a peer has on order at once.
pub const MIN_REQUEST_DEPTH: u32 = 4;
/// The most requests a peer has on order at once.
pub const MAX_REQUEST_DEPTH: u32 = 64;

/// Requests past what a peer was given before it counts as a flood and is
/// dropped. A client that asks for more than our queue holds, or crosses
/// our choke, stays far below it.
pub const MAX_EXCESS_REQUESTS: u32 = 2048;
/// How much of that excess one request we take forgives.
pub const EXCESS_FORGIVEN_PER_BLOCK: u32 = 4;
/// The depth a new peer starts with, before its speed is known.
pub const INITIAL_REQUEST_DEPTH: u32 = 16;
/// How many seconds of the peer's measured speed its queue holds: enough to
/// cover the round trip between a block arriving and the next request
/// reaching it, so the peer never sits idle waiting to be asked.
const QUEUE_SECONDS: f64 = 2.0;
/// The block size the depth is reckoned in.
const DEPTH_BLOCK: f64 = 16.0 * 1024.0;

/// The request depth that keeps [`QUEUE_SECONDS`] of a peer's measured
/// download speed on order, within [`MIN_REQUEST_DEPTH`] and
/// [`MAX_REQUEST_DEPTH`].
pub fn request_depth_for(bytes_per_sec: f64) -> u32 {
    let blocks = (bytes_per_sec * QUEUE_SECONDS / DEPTH_BLOCK).ceil();
    (blocks as u32).clamp(MIN_REQUEST_DEPTH, MAX_REQUEST_DEPTH)
}

/// One peer's protocol state.
pub struct PeerSession {
    phase: Phase,
    remote_peer_id: [u8; 20],
    /// The peer said it wants data from us.
    peer_interested: bool,
    /// We have choked this peer.
    we_choked: bool,
    /// We want the peer's pieces.
    we_interested: bool,
    /// The peer has choked us, so it is not sending.
    they_choked: bool,
    /// The peer's bitfield as last advertised.
    remote_bitfield: Vec<u8>,
    /// Set once the peer has sent a bitfield or `have all`.
    have_bitfield: bool,
    /// The peer's advertised download window in pieces; 0 means unlimited.
    download_window: u32,
    /// Blocks we have asked this peer for, so a duplicate is detected (NFR-26).
    requested: BTreeMap<u32, BTreeSet<u32>>,
    uploads: BTreeMap<u32, UploadSlot>,
    /// How many requests `uploads` holds.
    queued_uploads: usize,
    /// Requests we could not take (choked, or the queue full), less
    /// [`EXCESS_FORGIVEN_PER_BLOCK`] for each one we did: a peer that keeps
    /// asking past what it is given is flooding us (PLAN-safety.md S6).
    excess_requests: u32,
    counters: PeerCounters,
    /// Time since the peer's last message.
    idle: Duration,
    /// Since when the peer has owed us blocks without delivering one: set
    /// when a request goes out to a peer that owed nothing, moved on by each
    /// block, cleared when it owes nothing (see [`REQUEST_TIMEOUT`]).
    waiting_since: Option<Instant>,
    /// Until when the peer is not asked for anything, after its requests
    /// timed out.
    snubbed_until: Option<Instant>,
    /// How many requests this peer may have on order, from its speed.
    request_depth: u32,
    /// Bytes delivered since the speed was last sampled, and when that was.
    rate_bytes: u64,
    rate_since: Option<Instant>,
    /// The peer's download speed to us, smoothed, in bytes per second.
    down_rate: f64,
}

impl PeerSession {
    fn new(remote_peer_id: [u8; 20]) -> Self {
        Self {
            phase: Phase::Handshaking,
            remote_peer_id,
            peer_interested: false,
            // We have choked this peer until it shows interest.
            we_choked: true,
            we_interested: false,
            // A peer starts choking us and un-chokes when it wants to serve
            // (BEP 3). Requesting before that is a protocol violation, which
            // some clients answer by dropping the connection.
            they_choked: true,
            remote_bitfield: Vec::new(),
            have_bitfield: false,
            download_window: 0,
            requested: BTreeMap::new(),
            uploads: BTreeMap::new(),
            queued_uploads: 0,
            excess_requests: 0,
            counters: PeerCounters::default(),
            idle: Duration::ZERO,
            waiting_since: None,
            snubbed_until: None,
            request_depth: INITIAL_REQUEST_DEPTH,
            rate_bytes: 0,
            rate_since: None,
            down_rate: 0.0,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn remote_peer_id(&self) -> [u8; 20] {
        self.remote_peer_id
    }
    pub fn peer_interested(&self) -> bool {
        self.peer_interested
    }
    pub fn we_choked(&self) -> bool {
        self.we_choked
    }
    pub fn they_choked(&self) -> bool {
        self.they_choked
    }
    pub fn we_interested(&self) -> bool {
        self.we_interested
    }
    pub fn have_bitfield(&self) -> bool {
        self.have_bitfield
    }
    pub fn download_window(&self) -> u32 {
        self.download_window
    }
    pub fn counters(&self) -> PeerCounters {
        self.counters
    }
    pub fn downloaded(&self) -> u64 {
        self.counters.downloaded
    }
    pub fn uploaded(&self) -> u64 {
        self.counters.uploaded
    }
    /// The peer's bitfield, empty until it sends one.
    pub fn remote_bitfield(&self) -> &[u8] {
        &self.remote_bitfield
    }
    /// How many blocks of `piece` are outstanding to this peer.
    pub fn outstanding_for(&self, piece: u32) -> usize {
        self.requested.get(&piece).map_or(0, |s| s.len())
    }
    /// Total outstanding blocks to this peer.
    pub fn outstanding_total(&self) -> usize {
        self.requested.values().map(BTreeSet::len).sum()
    }
    /// How many requests this peer may have on order at once.
    pub fn request_depth(&self) -> u32 {
        self.request_depth
    }
    /// The peer's smoothed download speed to us, in bytes per second.
    pub fn down_rate(&self) -> f64 {
        self.down_rate
    }
    /// True while the peer is not asked for anything after its requests
    /// timed out.
    pub fn is_snubbed(&self, now: Instant) -> bool {
        self.snubbed_until.is_some_and(|until| now < until)
    }
}

/// A peer's state machine, driven by the engine.
pub struct PeerConnection {
    session: PeerSession,
    /// The torrent this connection serves, which the handshake names (BEP 3).
    info_hash: [u8; 20],
    /// A hybrid's other swarm hash, which a peer may name instead (BEP 52).
    also: Option<[u8; 20]>,
    local_peer_id: [u8; 20],
    reserved: [u8; 8],
    peer: PeerId,
    /// The id this peer assigned to `ut_metadata`, from its BEP 10 handshake.
    /// Requests *to* it must use this id; ours names what we accept (FR-21).
    peer_metadata_id: Option<u8>,
    peer_supports_extensions: bool,
    /// The peer set BEP 52's v2 bit in its handshake.
    peer_v2: bool,
    /// The size of the metadata this side holds, when it has any, which the
    /// extension handshake advertises so a peer can plan its requests (BEP 9).
    metadata_size: Option<u32>,
    /// The size of the metadata the *peer* holds, which it announced in its
    /// extension handshake (BEP 9).
    peer_metadata_size: Option<u32>,
    /// The id this peer assigned to `ut_pex`, from its BEP 10 handshake. `None`
    /// when it does not speak the extension, in which case PEX messages must
    /// not be sent to it (FR-18).
    peer_pex_id: Option<u8>,
    pub pex_enabled: bool,
    /// Open without saying which pieces we hold, for super-seeding
    /// (BEP 16): pieces are then shown one `have` at a time.
    pub hide_pieces: bool,
    /// Both sides advertised the fast extension (BEP 6).
    fast: bool,
    /// Pieces the peer lets us fetch while it chokes us (BEP 6), as it
    /// named them; at most `MAX_ALLOWED_FAST`.
    allowed_fast: Vec<u32>,
    /// Pieces we let the peer fetch while we choke it (BEP 6).
    granted: BTreeSet<u32>,
    /// The port this client listens on, for the extension handshake's `p`.
    listen_port: Option<u16>,
    /// The port the peer listens on, from its extension handshake's `p`.
    peer_listen_port: Option<u16>,
}

/// The most allowed-fast pieces kept from one peer; more is a peer trying to
/// make us hold its list.
pub const MAX_ALLOWED_FAST: usize = 32;

impl PeerConnection {
    /// Create a connection whose handshake has already completed.
    pub fn new(
        peer: PeerId,
        local_peer_id: [u8; 20],
        info_hash: [u8; 20],
        remote_peer_id: [u8; 20],
        reserved: [u8; 8],
    ) -> Self {
        Self {
            session: PeerSession::new(remote_peer_id),
            info_hash,
            also: None,
            local_peer_id,
            reserved,
            peer,
            peer_metadata_id: None,
            peer_supports_extensions: false,
            peer_v2: false,
            metadata_size: None,
            peer_metadata_size: None,
            peer_pex_id: None,
            pex_enabled: true,
            hide_pieces: false,
            fast: false,
            allowed_fast: Vec::new(),
            granted: BTreeSet::new(),
            listen_port: None,
            peer_listen_port: None,
        }
    }

    /// True when both sides speak the fast extension (BEP 6).
    pub fn supports_fast(&self) -> bool {
        self.fast
    }

    /// True when the peer said it speaks v2 for this torrent (BEP 52), so it
    /// may answer hash requests.
    pub fn supports_v2(&self) -> bool {
        self.peer_v2
    }

    /// Pieces this peer allows us to fetch while it chokes us.
    pub fn allowed_fast(&self) -> &[u32] {
        &self.allowed_fast
    }

    /// Whether we let this peer fetch `piece` while we choke it.
    pub fn granted(&self, piece: u32) -> bool {
        self.granted.contains(&piece)
    }

    /// Let the peer fetch `pieces` even while we choke it (BEP 6), returning
    /// the `allowed fast` messages to send. Nothing without the extension.
    pub fn grant_allowed_fast(&mut self, pieces: impl IntoIterator<Item = u32>) -> Vec<Message> {
        if !self.fast {
            return Vec::new();
        }
        pieces
            .into_iter()
            .filter(|p| self.granted.insert(*p))
            .map(|index| Message::AllowedFast { index })
            .collect()
    }

    /// The port this client listens on, sent in the extension handshake.
    pub fn set_listen_port(&mut self, port: Option<u16>) {
        self.listen_port = port.filter(|p| *p != 0);
    }

    /// The port the peer said it listens on, once its extension handshake
    /// arrived.
    pub fn peer_listen_port(&self) -> Option<u16> {
        self.peer_listen_port
    }

    /// Tell this connection how large the metadata it can serve is, which goes
    /// out in the extension handshake (FR-21).
    pub fn set_metadata_size(&mut self, size: Option<u32>) {
        self.metadata_size = size;
    }

    /// The torrent this connection serves.
    pub fn info_hash(&self) -> [u8; 20] {
        self.info_hash
    }

    /// The id this peer wants `ut_metadata` messages addressed with, when it
    /// offers the extension at all (BEP 10, FR-21).
    pub fn metadata_id(&self) -> Option<u8> {
        self.peer_metadata_id
    }

    /// The size of the metadata the peer holds, when it said so (BEP 9).
    pub fn peer_metadata_size(&self) -> Option<u32> {
        self.peer_metadata_size
    }

    /// The id this peer wants `ut_pex` messages addressed with, when it offers
    /// the extension at all (BEP 10, FR-18).
    pub fn pex_id(&self) -> Option<u8> {
        self.peer_pex_id
    }

    /// True when both sides can exchange `ut_pex` (FR-18).
    pub fn supports_pex(&self) -> bool {
        self.peer_pex_id.is_some()
    }

    pub fn peer(&self) -> PeerId {
        self.peer
    }
    pub fn session(&self) -> &PeerSession {
        &self.session
    }
    /// The connection's lifecycle phase.
    pub fn phase(&self) -> Phase {
        self.session.phase
    }

    /// The handshake bytes this side sends (BEP 3, 68 bytes).
    pub fn handshake(&self) -> Vec<u8> {
        build_handshake(self.info_hash, self.reserved, self.local_peer_id)
    }

    /// Also take a peer that names `hash`: a hybrid's v2 swarm (BEP 52).
    pub fn also_accept(&mut self, hash: Option<[u8; 20]>) {
        self.also = hash;
    }

    /// Consume a handshake from the peer, completing the exchange.
    ///
    /// A peer naming a different torrent is refused: adopting it would attach
    /// another torrent's peer to this engine's piece bookkeeping.
    pub fn accept_handshake(&mut self, raw: &[u8]) -> Result<[u8; 20], underpass_wire::WireError> {
        let hs: Handshake = parse_handshake(raw)?;
        if hs.info_hash != self.info_hash {
            if self.also != Some(hs.info_hash) {
                return Err(underpass_wire::WireError::WrongInfoHash);
            }
            // A peer from a hybrid's v2 swarm: the connection is in that
            // swarm from here on.
            self.info_hash = hs.info_hash;
        }
        self.peer_supports_extensions = hs.reserved[5] & 0x10 != 0;
        self.peer_v2 = hs.reserved[7] & underpass_wire::V2_BIT != 0;
        self.fast = underpass_wire::supports_fast(&self.reserved) && underpass_wire::supports_fast(&hs.reserved);
        self.session.remote_peer_id = hs.peer_id;
        self.session.phase = Phase::Ready;
        Ok(hs.peer_id)
    }

    /// Handle one incoming message.
    ///
    /// A message that breaks a protocol rule is counted, and where continuing
    /// would corrupt state the connection is closed instead (NFR-26).
    pub fn on_message(&mut self, msg: Message, selector: &mut Selector<impl underpass_select::PiecePriority>) -> Output {
        self.session.idle = Duration::ZERO;
        match msg {
            Message::KeepAlive => Output {
                events: vec![Event::KeepAlive],
                ..Default::default()
            },

            Message::Choke { choked } => {
                self.session.they_choked = choked;
                // With the fast extension a choke cancels nothing: the peer
                // rejects what it will not send, or sends it anyway (BEP 6).
                if choked && !self.fast {
                    // A choking peer will not answer, so drop what we asked it.
                    // The selector must forget these blocks or they stall.
                    let mut outstanding: Vec<(u32, u32)> = Vec::new();
                    for (piece, blocks) in &self.session.requested {
                        for begin in blocks.iter() {
                            outstanding.push((*piece, *begin));
                        }
                    }
                    for (piece, begin) in outstanding {
                        // Only this peer's request: in the endgame another
                        // peer may hold the same block on order.
                        selector.cancel_block_from(self.peer, piece, begin);
                    }
                    self.session.requested.clear();
                    self.session.waiting_since = None;
                }
                Output {
                    events: vec![Event::ChokeChanged { choked }],
                    ..Default::default()
                }
            }

            Message::Interested { interested } => {
                // Whether that earns it an upload slot is the engine's
                // choker's call, not this message's.
                self.session.peer_interested = interested;
                Output {
                    events: vec![Event::InterestChanged { interested }],
                    ..Default::default()
                }
            }

            Message::Have { index } => {
                if index >= selector.piece_count() {
                    return self.protocol_violation("have for a piece past the end");
                }
                let bits = &mut self.session.remote_bitfield;
                let byte = (index / 8) as usize;
                if bits.len() <= byte {
                    bits.resize(byte + 1, 0);
                }
                bits[byte] |= 0x80 >> (index % 8);
                // One bit and one availability sample. Re-recording the whole
                // bitfield, as this did, cost a pass over every piece for each
                // `have` a peer sent.
                selector.peer_got_piece(self.peer, index);
                Output {
                    events: vec![Event::BitfieldChanged {
                        pieces: selector.piece_count(),
                    }],
                    ..Default::default()
                }
            }

            Message::Bitfield { bits } => {
                if self.session.have_bitfield {
                    // A second bitfield is a protocol violation (BEP 3).
                    return self.protocol_violation("second bitfield");
                }
                self.session.have_bitfield = true;
                self.session.remote_bitfield = bits.clone();
                // Register the peer with the scheduler so it can serve blocks.
                selector.add_peer(self.peer, bits);
                Output {
                    events: vec![Event::BitfieldChanged {
                        pieces: selector.piece_count(),
                    }],
                    ..Default::default()
                }
            }

            Message::HaveAll => {
                if self.session.have_bitfield {
                    return self.protocol_violation("have all after a bitfield");
                }
                self.session.have_bitfield = true;
                let bits = vec![0xFFu8; (selector.piece_count() as usize).div_ceil(8)];
                self.session.remote_bitfield = bits.clone();
                selector.add_peer(self.peer, bits);
                Output {
                    events: vec![Event::BitfieldChanged {
                        pieces: selector.piece_count(),
                    }],
                    ..Default::default()
                }
            }

            Message::HaveNone => {
                if self.session.have_bitfield {
                    return self.protocol_violation("have none after a bitfield");
                }
                self.session.have_bitfield = true;
                let bits = vec![0u8; (selector.piece_count() as usize).div_ceil(8)];
                self.session.remote_bitfield = bits.clone();
                selector.add_peer(self.peer, bits);
                Output {
                    events: vec![Event::BitfieldChanged {
                        pieces: selector.piece_count(),
                    }],
                    ..Default::default()
                }
            }

            Message::SuggestPiece { index } => {
                if index < selector.piece_count() {
                    selector.suggest(self.peer, index);
                }
                Output::default()
            }

            Message::AllowedFast { index } => {
                if index < selector.piece_count()
                    && self.allowed_fast.len() < MAX_ALLOWED_FAST
                    && !self.allowed_fast.contains(&index)
                {
                    self.allowed_fast.push(index);
                }
                Output::default()
            }

            Message::RejectRequest { index, begin, .. } => {
                let ours = self
                    .session
                    .requested
                    .get_mut(&index)
                    .is_some_and(|blocks| blocks.remove(&begin));
                if !ours {
                    // Most often a reject crossing our own cancel.
                    self.session.counters.malformed_dropped += 1;
                    return Output::default();
                }
                if self.session.requested.get(&index).is_some_and(BTreeSet::is_empty) {
                    self.session.requested.remove(&index);
                }
                if self.session.requested.is_empty() {
                    self.session.waiting_since = None;
                }
                // The block goes back to the selector for another peer.
                selector.cancel_block_from(self.peer, index, begin);
                Output::default()
            }

            Message::Port { .. } => Output::default(),

            Message::Request { index, begin, length } => {
                if index >= selector.piece_count() {
                    return self.protocol_violation("request for a piece past the end");
                }
                if length == 0 || length > 128 * 1024 {
                    return self.protocol_violation("request length out of range");
                }
                // A choked peer's requests are dropped (BEP 3): it learns
                // to ask again when it is unchoked. With the fast extension
                // it is told so, unless the piece is one we let it fetch
                // while choked (BEP 6).
                let reject = Message::RejectRequest { index, begin, length };
                if (self.session.we_choked && !self.granted.contains(&index))
                    || self.session.queued_uploads >= MAX_QUEUED_UPLOADS
                {
                    self.session.excess_requests += 1;
                    if self.session.excess_requests > MAX_EXCESS_REQUESTS {
                        return self.protocol_violation("request flood");
                    }
                    return if self.fast { Output::with_message(reject) } else { Output::default() };
                }
                let slot = self.session.uploads.entry(index).or_default();
                if slot.sent.insert(begin, length).is_some() {
                    // Asked twice: the first is still queued.
                    return Output::default();
                }
                self.session.queued_uploads += 1;
                self.session.excess_requests = self.session.excess_requests.saturating_sub(EXCESS_FORGIVEN_PER_BLOCK);
                self.session.counters.blocks_sent += 1;
                self.session.counters.uploaded += u64::from(length);
                Output {
                    events: vec![Event::BlockRequested {
                        piece: index,
                        begin,
                        length,
                    }],
                    ..Default::default()
                }
            }

            Message::Cancel { index, begin, length } => {
                let withdrew = self.forget_upload(index, begin);
                if withdrew {
                    self.session.counters.requests_cancelled += 1;
                }
                // With the fast extension every request gets an answer: a
                // withdrawn one is answered with a reject (BEP 6).
                let to_send = if withdrew && self.fast {
                    vec![Message::RejectRequest { index, begin, length }]
                } else {
                    Vec::new()
                };
                Output {
                    to_send,
                    events: vec![Event::RequestCancelled {
                        piece: index,
                        begin,
                    }],
                    ..Default::default()
                }
            }

            Message::Piece { index, begin, block } => {
                if index >= selector.piece_count() {
                    return self.protocol_violation("piece for an index past the end");
                }
                // With the fast extension a choking peer may still send what
                // it did not reject, and its allowed-fast pieces (BEP 6).
                if self.session.they_choked && !self.fast {
                    return self.protocol_violation("piece data from a choking peer");
                }
                let wanted = self
                    .session
                    .requested
                    .get(&index)
                    .is_some_and(|blocks| blocks.contains(&begin));
                if !wanted {
                    // Unsolicited data is protocol noise; the endgame phase
                    // makes this a duplicate, which is safe to drop.
                    self.session.counters.malformed_dropped += 1;
                    return Output::default();
                }
                if let Some(blocks) = self.session.requested.get_mut(&index) {
                    blocks.remove(&begin);
                    if blocks.is_empty() {
                        self.session.requested.remove(&index);
                    }
                }
                // The peer is delivering: its clock starts again, or stops
                // when it owes nothing more.
                self.session.waiting_since = if self.session.requested.is_empty() {
                    None
                } else {
                    Some(Instant::now())
                };
                self.session.rate_bytes += block.len() as u64;
                self.session.counters.blocks_received += 1;
                self.session.counters.downloaded += block.len() as u64;
                selector.block_delivered(self.peer, index, begin);
                Output {
                    events: vec![Event::BlockReceived {
                        piece: index,
                        begin,
                        data: block,
                    }],
                    ..Default::default()
                }
            }

            // BEP 10. Id 0 is the extension handshake itself, which says which
            // id this peer wants `ut_metadata` addressed with; our own id is
            // what it will use when sending metadata to us, which the engine
            // routes to the magnet's exchange (FR-21).
            Message::HashRequest(_) | Message::Hashes { .. } | Message::HashReject(_) => {
                Output { events: vec![Event::Hash(msg)], ..Output::default() }
            }
            Message::Extended { id, payload } | Message::ExtendedUnknown { id, payload } => {
                if id == underpass_wire::metadata::EXTENSION_HANDSHAKE_ID {
                    let handshake = underpass_wire::metadata::decode_handshake(&payload);
                    self.peer_metadata_id = handshake.map(|(metadata_id, _)| metadata_id);
                    self.peer_metadata_size = handshake.and_then(|(_, size)| size);
                    // `ut_pex` shares the same handshake (BEP 11).
                    if self.pex_enabled { self.peer_pex_id = underpass_wire::pex::handshake_id(&payload); }
                    self.peer_listen_port = underpass_wire::metadata::decode_listen_port(&payload);
                    Output::default()
                } else if id == underpass_wire::metadata::UT_METADATA_ID
                    || self.pex_enabled && id == underpass_wire::pex::UT_PEX_ID
                {
                    Output {
                        events: vec![Event::Extended { id, payload }],
                        ..Default::default()
                    }
                } else {
                    // An extension this client does not speak.
                    Output::default()
                }
            }
        }
    }

    /// Send the opening exchange once the handshake is done (BEP 3, FR-15).
    ///
    /// We declare interest, the peer's bitfield is registered with the
    /// scheduler, and our own bitfield goes out. The peer stays choked until
    /// the engine's choker gives it an upload slot. Doing this in one place is
    /// what keeps a connection from sitting silent: a peer that is never told
    /// what we hold never sends a bitfield, and the scheduler has nothing to
    /// request from.
    pub fn activate(&mut self, selector: &mut Selector<impl underpass_select::PiecePriority>) -> Output {
        if self.session.phase != Phase::Ready {
            return Output::default();
        }
        self.session.have_bitfield = false;
        // The opening exchange declares our interest (BEP 3), so our own
        // interest flag has to match what we send: a flag that stayed false
        // silenced every request we would have made.
        self.session.we_choked = true;
        self.session.peer_interested = false;
        self.session.we_interested = true;
        self.session.requested.clear();
        self.session.waiting_since = None;
        self.session.uploads.clear();
        self.session.queued_uploads = 0;
        // Registering an all-zero bitfield marks the peer in the scheduler's
        // table; its real availability arrives with its own bitfield.
        selector.add_peer(self.peer, vec![0u8; (selector.piece_count() as usize).div_ceil(8)]);
        // A torrent whose metadata has not arrived has no pieces, so it has no
        // bitfield to send: an empty one is malformed on the wire, and a
        // magnet only needs to say it is interested (FR-21).
        let bits = underpass_wire::bitfield(selector.piece_count(), |p| selector.has_piece(p));
        let mut to_send = Vec::with_capacity(4);
        let held = selector.have_count();
        if self.hide_pieces {
            // Super-seeding: we appear to hold nothing yet (BEP 16).
            if self.fast {
                to_send.push(Message::HaveNone);
            }
        } else if self.fast && held == 0 {
            // BEP 6: one of bitfield, have all or have none must open.
            to_send.push(Message::HaveNone);
        } else if self.fast && held == selector.piece_count() {
            to_send.push(Message::HaveAll);
        } else if !bits.is_empty() {
            to_send.push(Message::Bitfield { bits });
        }
        to_send.push(Message::interested());
        // BEP 10: the extension handshake tells the peer which id we accept
        // `ut_metadata` messages on, and a peer that never sees it will not
        // send metadata to us (FR-21).
        if self.peer_supports_extensions {
            to_send.push(Message::Extended {
                id: underpass_wire::metadata::EXTENSION_HANDSHAKE_ID,
                payload: underpass_wire::metadata::encode_handshake_full(
                    self.metadata_size,
                    self.pex_enabled,
                    self.listen_port,
                ),
            });
        }
        Output {
            to_send,
            events: Vec::new(),
            close: None,
        }
    }

    /// Choke or un-choke this peer from the engine's policy.
    pub fn set_choked(&mut self, choked: bool) -> Output {
        if self.session.we_choked == choked {
            return Output::default();
        }
        self.session.we_choked = choked;
        if choked {
            // Choking a peer discards the requests it made of us (BEP 3); it
            // asks again once unchoked. Our own requests to it are
            // untouched: choking is about what we send, not what we fetch.
            // With the fast extension each dropped request is rejected, and
            // requests for pieces it may fetch while choked stay (BEP 6).
            let mut to_send = vec![Message::choke()];
            let uploads = std::mem::take(&mut self.session.uploads);
            self.session.queued_uploads = 0;
            for (piece, slot) in uploads {
                if self.fast && self.granted.contains(&piece) {
                    self.session.queued_uploads += slot.sent.len();
                    self.session.uploads.insert(piece, slot);
                    continue;
                }
                if self.fast {
                    to_send.extend(slot.sent.iter().map(|(&begin, &length)| Message::RejectRequest {
                        index: piece,
                        begin,
                        length,
                    }));
                }
            }
            return Output {
                to_send,
                ..Default::default()
            };
        }
        Output::with_message(Message::unchoke())
    }

    /// Send or retract our interest in the peer's pieces.
    pub fn set_interested(&mut self, interested: bool) -> Output {
        if self.session.we_interested == interested {
            return Output::default();
        }
        self.session.we_interested = interested;
        Output::with_message(if interested {
            Message::interested()
        } else {
            Message::not_interested()
        })
    }

    /// Choose the next block to request from this peer, recording it.
    ///
    /// A peer may be asked only when it is interested in us, we have not
    /// choked it, and it has not choked us.
    pub fn next_request(&mut self, selector: &mut Selector<impl underpass_select::PiecePriority>) -> Option<underpass_select::BlockRequest> {
        // Ask only while we want the peer's data and it has un-choked us. The
        // peer's interest in *our* pieces says nothing about whether we may
        // request from it: gating on that (as this did) meant a leecher never
        // asked a seed for anything, because a seed is not interested in an
        // empty peer (FR-15).
        // While choked, only the peer's allowed-fast pieces may be asked for
        // (BEP 6).
        let choked_but_allowed = self.session.they_choked && self.fast && !self.allowed_fast.is_empty();
        if !self.session.we_interested || self.session.they_choked && !choked_but_allowed {
            return None;
        }
        let now = Instant::now();
        if self.session.is_snubbed(now) {
            return None;
        }
        if self.session.outstanding_total() >= self.session.request_depth as usize {
            return None;
        }
        let action = if choked_but_allowed {
            selector.next_request_in(self.peer, &self.allowed_fast)
        } else {
            selector.next_request(self.peer)
        };
        match action {
            Action::Request(r) => {
                if self.session.requested.is_empty() {
                    self.session.waiting_since = Some(now);
                }
                self.session
                    .requested
                    .entry(r.piece)
                    .or_default()
                    .insert(r.begin);
                Some(r)
            }
            Action::Idle => None,
        }
    }

    /// Take back our requests from a peer that has delivered nothing for
    /// [`REQUEST_TIMEOUT`], returning the `cancel`s to send.
    ///
    /// The blocks go back to the selector so other peers can fetch them, and
    /// the peer is not asked again for [`SNUB_PAUSE`]. Its queue drops to the
    /// minimum, to grow again with what it actually delivers. A block it
    /// sends late is dropped as unrequested; the copy from another peer is
    /// the one kept.
    pub fn expire_requests(&mut self, now: Instant, selector: &mut Selector<impl underpass_select::PiecePriority>) -> Vec<Message> {
        let Some(since) = self.session.waiting_since else {
            return Vec::new();
        };
        if now.saturating_duration_since(since) < REQUEST_TIMEOUT {
            return Vec::new();
        }
        let block = selector.block_size();
        let mut cancels = Vec::new();
        for (piece, blocks) in std::mem::take(&mut self.session.requested) {
            let size = selector.piece_size(piece);
            for begin in blocks {
                selector.cancel_block_from(self.peer, piece, begin);
                cancels.push(Message::Cancel {
                    index: piece,
                    begin,
                    length: block.min(size.saturating_sub(begin)),
                });
            }
        }
        self.session.waiting_since = None;
        self.session.snubbed_until = Some(now + SNUB_PAUSE);
        self.session.request_depth = MIN_REQUEST_DEPTH;
        self.session.down_rate = 0.0;
        self.session.counters.requests_timed_out += 1;
        cancels
    }

    /// Sample the peer's download speed, at most once a second, and size its
    /// request queue to it (see [`request_depth_for`]).
    ///
    /// A fixed queue of 16 left a fast peer idle between a block landing and
    /// the next request reaching it, and gave a slow one more blocks than it
    /// could deliver before they were needed elsewhere.
    pub fn sample_rate(&mut self, now: Instant) {
        let session = &mut self.session;
        let Some(since) = session.rate_since else {
            session.rate_since = Some(now);
            session.rate_bytes = 0;
            return;
        };
        let elapsed = now.saturating_duration_since(since).as_secs_f64();
        if elapsed < 1.0 {
            return;
        }
        let rate = session.rate_bytes as f64 / elapsed;
        // Smoothed over a few seconds, so one burst or gap does not swing
        // the queue.
        session.down_rate = if session.down_rate == 0.0 {
            rate
        } else {
            session.down_rate * 0.6 + rate * 0.4
        };
        session.rate_bytes = 0;
        session.rate_since = Some(now);
        // A peer that has us choked keeps the depth it had, so it starts
        // where it left off once it unchokes.
        if !session.they_choked {
            session.request_depth = request_depth_for(session.down_rate);
        }
    }

    /// Withdraw a block request, because another peer delivered it first
    /// during the endgame. Returns the `cancel` to send, or `None` if this
    /// peer was not waiting on it any more.
    /// Record that a request the peer made has been answered, or will not
    /// be, so it stops counting toward [`MAX_QUEUED_UPLOADS`].
    pub fn upload_served(&mut self, piece: u32, begin: u32) {
        self.forget_upload(piece, begin);
    }

    /// Requests the peer has made that are not yet answered.
    pub fn queued_uploads(&self) -> usize {
        self.session.queued_uploads
    }

    fn forget_upload(&mut self, piece: u32, begin: u32) -> bool {
        let Some(slot) = self.session.uploads.get_mut(&piece) else {
            return false;
        };
        let removed = slot.sent.remove(&begin).is_some();
        if slot.sent.is_empty() {
            self.session.uploads.remove(&piece);
        }
        if removed {
            self.session.queued_uploads -= 1;
        }
        removed
    }

    pub fn withdraw_request(&mut self, piece: u32, begin: u32, length: u32) -> Option<Message> {
        let blocks = self.session.requested.get_mut(&piece)?;
        if !blocks.remove(&begin) {
            return None;
        }
        if blocks.is_empty() {
            self.session.requested.remove(&piece);
        }
        if self.session.requested.is_empty() {
            self.session.waiting_since = None;
        }
        Some(Message::Cancel {
            index: piece,
            begin,
            length,
        })
    }

    /// Advance the idle clock; returns a disconnect when the peer is silent
    /// past the limit.
    pub fn tick(&mut self, elapsed: Duration, idle_limit: Duration) -> Option<Disconnect> {
        if self.session.phase == Phase::Closed {
            return None;
        }
        self.session.idle += elapsed;
        if self.session.idle > idle_limit {
            self.session.phase = Phase::Closed;
            return Some(Disconnect::Timeout);
        }
        None
    }

    /// Close the connection for a reason.
    pub fn close(&mut self, why: Disconnect) -> Output {
        self.session.phase = Phase::Closed;
        Output {
            to_send: Vec::new(),
            events: Vec::new(),
            close: Some(why),
        }
    }

    /// Count a protocol violation and close the connection.
    fn protocol_violation(&mut self, _why: &str) -> Output {
        self.session.counters.malformed_dropped += 1;
        self.session.phase = Phase::Closed;
        Output {
            to_send: Vec::new(),
            events: Vec::new(),
            close: Some(Disconnect::Protocol),
        }
    }
}

impl std::fmt::Debug for PeerConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConnection")
            .field("peer", &self.peer)
            .field("phase", &self.session.phase)
            .field("we_choked", &self.session.we_choked)
            .field("they_choked", &self.session.they_choked)
            .field("interested", &self.session.we_interested)
            .finish()
    }
}
