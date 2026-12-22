//! The session: owns the connections and drives the tick loop (FR-13, FR-26,
//! FR-10, NFR-13, NFR-28).
//!
//! One `Session` drives every connection for a single torrent from the engine
//! thread, which already exists, so no extra thread is added (NFR-13). The loop
//! is non-blocking: a peer that says nothing is serviced and skipped rather
//! than waited on.

use crate::link::PeerLink;
use crate::net::DialOutcome;
use crate::transport::{PeerListener, TcpTransport, TransportError};
use underpass_wire::Message;
use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A peer's connection id within the session.
pub type ConnId = u32;

/// A handshaken peer and its transfer rates, in bytes per second.
pub struct ConnectedPeer<'a> {
    pub address: &'a str,
    pub transport: &'static str,
    pub download_rate: u64,
    pub upload_rate: u64,
}

/// Bytes a connection may hold unsent before the session stops handing it
/// more messages: the send buffer ([`crate::link::send_buffer`], 256 KiB by
/// default). The writer wakes the engine when the queue falls below half of
/// it, so a fast peer's socket stays fed while the engine refills it; a slow
/// one parks no more than this (PLAN-architecture.md A3). It was 64 KiB a
/// 250 ms pass, which capped a connection's upload at 256 KiB/s.
fn send_high_water() -> usize {
    crate::link::send_buffer()
}

/// Dials a session may have in flight at once, by default. Each is a task on
/// the network thread, not a blocked engine, so this is about not flooding
/// the NAT table with half-open connections rather than about time (FR-26).
pub const MAX_HALF_OPEN: usize = underpass_core::tuning::HALF_OPEN.default as usize;

static HALF_OPEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(MAX_HALF_OPEN);

/// Set how many dials each session may have in flight, held to its bounds
/// ([`underpass_core::tuning::HALF_OPEN`]).
pub fn set_max_half_open(n: u64) {
    let n = underpass_core::tuning::HALF_OPEN.clamp(n);
    HALF_OPEN.store(usize::try_from(n).unwrap_or(usize::MAX), std::sync::atomic::Ordering::Relaxed);
}

/// How many dials each session may have in flight.
pub fn max_half_open() -> usize {
    HALF_OPEN.load(std::sync::atomic::Ordering::Relaxed)
}
/// Addresses a session remembers. Trackers, the DHT, and PEX all keep
/// offering peers, so the list is capped rather than left to grow (NFR-26).
pub const MAX_KNOWN_PEERS: usize = 1000;
/// A peer that has failed this many dials in a row is forgotten.
const MAX_DIAL_FAILURES: u32 = 5;
/// How soon a peer that was connected may be dialled again once it drops.
const RECONNECT_AFTER: Duration = Duration::from_secs(60);
/// The first retry delay after a failed dial; each further failure doubles it.
const RETRY_BASE: Duration = Duration::from_secs(60);
/// The longest a failed peer waits before its next try.
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// What the session remembers about dialling one address.
#[derive(Debug, Clone, Copy)]
struct DialRecord {
    /// When the last dial started or the last connection was made.
    last: Instant,
    /// Consecutive failed dials; zero once a dial succeeds.
    failures: u32,
}

impl DialRecord {
    /// True when the address may be dialled again at `now`.
    fn ready(&self, now: Instant) -> bool {
        let wait = if self.failures == 0 {
            RECONNECT_AFTER
        } else {
            let doublings = (self.failures - 1).min(8);
            (RETRY_BASE * 2u32.pow(doublings)).min(RETRY_MAX)
        };
        now.saturating_duration_since(self.last) >= wait
    }
}

/// What a session should be configured with.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// A peer that sends nothing for this long is dropped (FR-26).
    pub idle_timeout: Duration,
    /// Upper bound on simultaneous connections (FR-26).
    pub max_connections: usize,
    /// An optional seeding-ratio limit (FR-10). `None` is no limit.
    pub ratio_limit: Option<f64>,
    /// The port to listen on for inbound peers (FR-23).
    pub listen_port: u16,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(120),
            max_connections: 50,
            ratio_limit: None,
            listen_port: 6881,
        }
    }
}

/// A tick's result, published to the UI layer.
#[derive(Debug, Clone, Default)]
pub struct SessionReport {
    /// Connections dropped this tick, with the reason.
    pub dropped: Vec<(String, String)>,
    /// Addresses banned this tick for sending data that failed its hash,
    /// and why (PLAN-banning.md).
    pub banned: Vec<(std::net::IpAddr, crate::reputation::BanReason)>,
    /// Connections accepted this tick.
    pub accepted: u32,
    /// Connections opened outbound this tick.
    pub connected: u32,
    /// Peers added to the torrent's pool this tick.
    pub new_peers: Vec<String>,
    /// Peers a dial was attempted against and failed, with the reason. A
    /// silent failure here is what makes a dead peer look like a healthy one.
    pub dial_failures: Vec<(String, String)>,
    /// Connections dropped this tick, with the concrete reason: "protocol"
    /// alone is not enough to tell a malformed message from a mismatched
    /// torrent (FR-14, §5.4).
    /// True when the torrent reached completion this tick.
    pub completed: bool,
    /// Pieces verified and written this tick, so the caller can record them
    /// (FR-28, FR-31). Without this the session consumed them for its `have`
    /// messages and nothing ever saved the progress.
    pub pieces_completed: Vec<u32>,
    /// Pieces whose data is now synced to disk, to record as held in the
    /// database (FR-28). A piece is completed (and announced) once written,
    /// and durable only after the disk worker's next sync.
    pub pieces_durable: Vec<u32>,
    /// True when the ratio limit stopped the torrent this tick.
    pub ratio_limit_reached: bool,
    /// Bytes moved this tick, for the rate display.
    pub downloaded_delta: u64,
    pub uploaded_delta: u64,
    /// Blocks served to peers this tick (seeding).
    pub blocks_uploaded: u32,
    /// A file vanished or a write was rejected this tick. The bytes were not
    /// served and the piece was not marked held.
    pub disk_fault: Option<String>,
}

/// Which transport a connection rides on (FR-16).
///
/// Every connection, TCP (plain or through the VPN tunnel) or µTP, is a
/// [`PeerLink`] driven by the network runtime.
enum Transport {
    Link(Box<PeerLink>),
}

impl Transport {
    /// Write one framed message, translating whatever the transport returns into
    /// the one error type the session records.
    ///
    /// `Ok(false)` means the peer buffer pool cannot hold it yet, so the
    /// caller keeps it queued (NFR-7).
    fn send_message(&mut self, msg: &Message) -> Result<bool, TransportError> {
        match self {
            Transport::Link(t) => t.try_send_message(msg),
        }
    }

    /// Make room for `bytes` more of sending, if the budget allows.
    fn reserve_room(&mut self, bytes: usize) -> bool {
        match self {
            Transport::Link(t) => t.reserve_room(bytes),
        }
    }

    /// Read one framed message without blocking. `Ok(None)` means nothing is
    /// ready, so the tick can service every peer without awaiting any.
    fn try_read_message(&mut self) -> Result<Option<Message>, TransportError> {
        match self {
            Transport::Link(t) => t.try_read_message(),
        }
    }

    /// Write whatever the transport is still holding. An error means the
    /// connection is gone.
    fn flush_pending(&mut self) -> Result<(), TransportError> {
        match self {
            Transport::Link(t) => t.flush_pending(),
        }
    }

    /// Bytes accepted for sending but not yet on the wire.
    fn pending_len(&self) -> usize {
        match self {
            Transport::Link(t) => t.pending_len(),
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        match self {
            Transport::Link(t) => t.peer_addr(),
        }
    }
}

struct Conn {
    transport: Transport,
    /// This connection's slot in the process-wide connection pool, held
    /// for its life (NFR-7).
    _slot: Option<underpass_budget::Reservation>,
    /// Messages waiting to be written.
    outbox: Vec<Message>,
    /// The engine's peer id, used to route blocks and requests.
    peer: underpass_peer::PeerId,
    addr: String,
    last_active: Instant,
    /// Set for a peer that connected to us until its extension handshake
    /// says which port it listens on (BEP 10 `p`), which is then added to
    /// the known peers so the swarm stays two-way (FR-15, FR-23).
    learn_port: bool,
    /// True once a bitfield, `have`, or `have all` has been received, so a
    /// refused second bitfield is never sent.
    saw_bitfield: bool,
    /// True once our own bitfield has been queued, so exactly one is sent.
    sent_bitfield: bool,
    /// Set once this connection has been asked for a block, so the log says
    /// whether a connection that stays open ever starts downloading.
    asked_for_a_block: bool,
    /// Set once a block has arrived on this connection.
    received_a_block: bool,
    /// True while a µTP connection is still completing its handshake. Such a
    /// connection has no engine peer yet, so messages are dropped until the
    /// handshake lands (FR-16).
    opening: bool,
}

/// Framing ahead of a `piece` message's block: length, id, index, begin.
const PIECE_HEADER: usize = 13;

/// True when the budget can take one more connection: a slot and its buffer
/// baseline (NFR-7).
fn budget_has_room_for_a_connection() -> bool {
    let budget = underpass_budget::current();
    let buffers = budget.stats(underpass_budget::Pool::PeerBuffers);
    !budget.is_exhausted(underpass_budget::Pool::Connections)
        && buffers.limit_bytes.saturating_sub(buffers.live_bytes)
            >= crate::transport::CONNECTION_BUFFER_BASELINE as u64
}

impl Drop for Session {
    fn drop(&mut self) {
        crate::mse::unregister(self.engine.info_hash());
        if let Some(v2) = self.engine.v2_swarm() {
            crate::mse::unregister(v2);
        }
    }
}

/// One torrent's live connections.
pub struct Session {
    pub engine: crate::TorrentEngine,
    config: SessionConfig,
    conns: HashMap<ConnId, Conn>,
    next_id: ConnId,
    listener: Option<PeerListener>,
    /// Dial history per address, which is what spaces out retries: a peer
    /// that dropped is redialled after a pause, and one that keeps failing
    /// backs off and is eventually forgotten (FR-26).
    attempts: HashMap<SocketAddr, DialRecord>,
    /// Addresses with a dial in flight on the network thread.
    dialing: HashSet<SocketAddr>,
    /// Where the network thread delivers finished dials.
    dial_tx: mpsc::Sender<DialOutcome>,
    dial_rx: mpsc::Receiver<DialOutcome>,
    /// Peers learned from trackers and the DHT (FR-25), in arrival order.
    known: Vec<SocketAddr>,
    /// The same addresses as `known`, for constant-time membership checks.
    known_set: HashSet<SocketAddr>,
    /// Known peers found in a hybrid's v2 swarm (BEP 52).
    v2_known: HashSet<SocketAddr>,
    filters: Vec<std::sync::Arc<dyn underpass_plugin::PeerFilter>>,
    pub policies_installed: bool,
    /// The revision of the piece-picking settings last given to the engine;
    /// 0 for none yet.
    pub picking_revision: u64,
    last_downloaded: u64,
    last_uploaded: u64,
    finished_reported: bool,
    ratio_reported: bool,
    /// Our peer id, for the handshake (see `local_handshake`).
    /// The client id, needed to rebuild the handshake once the port is known.
    local_peer_id: [u8; 20],
    /// This torrent's speed limits (FR-9).
    limits: crate::rate::Limits,
    /// The limits every torrent shares, when there are any (FR-9).
    global: Option<crate::rate::SharedLimits>,
    /// Encryption and the fast extension for new connections, shared with
    /// every other session and the listener.
    shared: std::sync::Arc<crate::Config>,
}

impl Session {
    /// Build a session for a torrent whose data lives in `store`.
    pub fn new(
        mut engine: crate::TorrentEngine,
        config: SessionConfig,
        local_peer_id: [u8; 20],
    ) -> Self {
        // A session that is not listening advertises no port: a peer must not
        // be told to dial back a port we never bound (FR-23).
        engine.set_listen_port(Some(config.listen_port).filter(|p| *p != 0));
        let info_hash = engine.info_hash();
        let (dial_tx, dial_rx) = mpsc::channel();
        // An inbound encrypted peer names its torrent only indirectly, so
        // the network thread needs to know which ones are served.
        crate::mse::register(info_hash);
        Self {
            engine,
            config,
            conns: HashMap::new(),
            next_id: 0,
            listener: None,
            attempts: HashMap::new(),
            dialing: HashSet::new(),
            dial_tx,
            dial_rx,
            known: Vec::new(),
            known_set: HashSet::new(),
            v2_known: HashSet::new(),
            filters: Vec::new(),
            policies_installed: false,
            picking_revision: 0,
            last_downloaded: 0,
            last_uploaded: 0,
            finished_reported: false,
            ratio_reported: false,
            local_peer_id,
            limits: crate::rate::Limits::default(),
            global: None,
            shared: crate::Config::shared(),
        }
    }

    /// Use the settings the host shares with every session and the listener,
    /// global limits included (FR-9, FR-24).
    pub fn share(&mut self, config: std::sync::Arc<crate::Config>) {
        self.global = Some(config.limits().clone());
        self.shared = config;
    }

    /// The settings this session shares.
    pub fn shared(&self) -> &std::sync::Arc<crate::Config> {
        &self.shared
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// The torrent this session serves, which is how an inbound peer is routed
    /// to it (BEP 3, FR-23).
    pub fn info_hash(&self) -> [u8; 20] {
        self.engine.info_hash()
    }

    /// Whether peers naming `hash` belong here: the torrent's own hash, or
    /// a hybrid's v2 swarm hash (BEP 52).
    pub fn serves(&self, hash: [u8; 20]) -> bool {
        hash == self.engine.info_hash() || self.engine.v2_swarm() == Some(hash)
    }

    /// Join a hybrid's v2 swarm as well (BEP 52): peers that name its hash
    /// are taken, encrypted ones too, and peers found there are dialled
    /// under it. `None` leaves it.
    pub fn set_v2_swarm(&mut self, hash: Option<[u8; 20]>) {
        let hash = hash.filter(|h| *h != self.engine.info_hash());
        if hash == self.engine.v2_swarm() {
            return;
        }
        if let Some(old) = self.engine.v2_swarm() {
            crate::mse::unregister(old);
        }
        if let Some(new) = hash {
            crate::mse::register(new);
        }
        self.engine.set_v2_swarm(hash);
    }

    /// A peer found in a hybrid's v2 swarm, to dial under that hash first.
    pub fn add_known_v2_peer(&mut self, addr: SocketAddr) {
        if self.engine.v2_swarm().is_some() {
            self.v2_known.insert(addr);
        }
        self.add_known_peer(addr);
    }

    /// The hash to name when dialling `addr` after `failures` failed dials.
    /// A hybrid tries each swarm's hash over both transports in turn,
    /// starting with the swarm the peer was found in.
    fn dial_hash(&self, addr: SocketAddr, failures: u32) -> [u8; 20] {
        match self.engine.v2_swarm() {
            Some(v2) if self.v2_known.contains(&addr) != ((failures / 2) % 2 == 1) => v2,
            _ => self.engine.info_hash(),
        }
    }

    pub fn connection_count(&self) -> usize {
        self.conns.len()
    }

    /// True when a new connection would exceed the configured limit (FR-26).
    pub fn at_connection_limit(&self) -> bool {
        self.conns.len() >= self.config.max_connections
    }

    /// Start listening for inbound peers (FR-23).
    ///
    /// A failure here is not fatal: a client that cannot be reached can still
    /// download, it just cannot seed.
    pub fn start_listening(&mut self) -> Result<u16, TransportError> {
        if self.listener.is_some() {
            return Ok(self.listener.as_ref().map_or(0, PeerListener::port));
        }
        match PeerListener::bind(self.config.listen_port) {
            Ok(l) => {
                let port = l.port();
                self.listener = Some(l);
                // The extension handshake carries the port a peer should
                // dial back on (BEP 10 `p`). Without it every peer assumes
                // 6881 and inbound connections only ever work by luck.
                self.engine.set_listen_port(Some(port));
                Ok(port)
            }
            Err(e) => Err(TransportError::Io(e)),
        }
    }

    /// Our handshake: built when sent, so it follows the fast-extension
    /// setting as it is now, as the connection's own state does.
    fn local_handshake(&self) -> Vec<u8> {
        self.local_handshake_for(self.engine.info_hash())
    }

    /// Our handshake naming `info_hash`: the torrent's own, or a hybrid's v2
    /// swarm hash for a peer in that swarm.
    fn local_handshake_for(&self, info_hash: [u8; 20]) -> Vec<u8> {
        underpass_wire::build_handshake(
            info_hash,
            self.engine.local_reserved(self.shared.fast_extension()),
            self.local_peer_id,
        )
    }

    /// The port actually being listened on, when listening.
    pub fn listen_port(&self) -> Option<u16> {
        self.listener.as_ref().map(PeerListener::port)
    }

    /// Peers that offered `ut_metadata`, with the id each wants used and the
    /// size of the metadata it holds, which is what a magnet asks for its
    /// metadata (BEP 9, FR-21).
    pub fn metadata_peers(&self) -> Vec<(underpass_peer::PeerId, u8, Option<u32>)> {
        self.engine.metadata_peers()
    }

    /// The peers still connected, so a caller can tell which requests are
    /// still worth waiting for (FR-26).
    pub fn live_peers(&self) -> Vec<underpass_peer::PeerId> {
        self.engine.live_peer_ids()
    }

    pub fn connected_peers(&self) -> Vec<ConnectedPeer<'_>> {
        let mut peers: Vec<_> = self.conns.iter().filter_map(|(&id, connection)| {
            if connection.opening {
                return None;
            }
            let (download_rate, upload_rate) = self.engine.peer_rates(connection.peer)?;
            let transport = match &connection.transport {
                Transport::Link(t) => match (t.is_utp(), t.is_encrypted()) {
                    (true, true) => "µTP, encrypted",
                    (true, false) => "µTP",
                    (false, true) => "TCP, encrypted",
                    (false, false) => "TCP",
                },
            };
            Some((id, ConnectedPeer {
                address: &connection.addr,
                transport,
                download_rate,
                upload_rate,
            }))
        }).collect();
        peers.sort_unstable_by_key(|(id, _)| *id);
        peers.into_iter().map(|(_, peer)| peer).collect()
    }

    /// Tell the session how large this torrent's metadata is, so its
    /// handshakes advertise the size to peers (FR-21).
    pub fn set_metadata_size(&mut self, size: Option<u32>) {
        self.engine.set_metadata_size(size);
    }

    /// Queue an extension message for one peer. False when it is gone.
    /// Send any message to `peer`; false when it is not connected.
    pub fn send_message(&mut self, peer: underpass_peer::PeerId, message: Message) -> bool {
        let Some(conn_id) = self.conn_for_peer(peer) else {
            return false;
        };
        self.send(conn_id, message);
        true
    }

    pub fn send_extension(&mut self, peer: underpass_peer::PeerId, id: u8, payload: Vec<u8>) -> bool {
        let Some(conn_id) = self.conn_for_peer(peer) else {
            return false;
        };
        self.send(conn_id, Message::Extended { id, payload });
        true
    }

    /// Record a peer address the client should try (FR-25).
    ///
    /// Once the list is full a new address is dropped: the ones already held
    /// are being worked through, and a forgotten failure frees a slot.
    pub fn set_peer_filters(&mut self, filters: Vec<std::sync::Arc<dyn underpass_plugin::PeerFilter>>) {
        self.filters = filters;
    }

    fn accepts(&self, addr: SocketAddr) -> bool {
        !self.engine.is_banned(addr.ip()) && self.filters.iter().all(|f| f.accepts(addr))
    }

    /// Close every connection from an address the engine banned since the
    /// last call, and forget it as a peer to dial; `accepts` keeps it out
    /// from then on, whichever source offers it (PLAN-banning.md).
    fn apply_bans(&mut self, report: &mut SessionReport) {
        let bans = self.engine.take_bans();
        if bans.is_empty() {
            return;
        }
        let banned: HashMap<std::net::IpAddr, crate::reputation::BanReason> = bans.iter().copied().collect();
        let reason = |addr: &SocketAddr| banned.get(&crate::reputation::ban_key(addr.ip())).copied();
        let is_banned = |addr: &SocketAddr| reason(addr).is_some();
        let ids: Vec<(ConnId, crate::reputation::BanReason)> = self
            .conns
            .iter()
            .filter_map(|(id, c)| Some((*id, reason(&c.addr.parse::<SocketAddr>().ok()?)?)))
            .collect();
        for (id, why) in ids {
            if let Some(conn) = self.conns.remove(&id) {
                self.engine.remove_connection(conn.peer);
                report.dropped.push((conn.addr, format!("banned: {}", why.as_str())));
            }
        }
        self.known.retain(|a| !is_banned(a));
        self.known_set.retain(|a| !is_banned(a));
        self.v2_known.retain(|a| !is_banned(a));
        self.attempts.retain(|a, _| !is_banned(a));
        report.banned.extend(bans);
    }

    /// Record a peer this client may trust with a local address: one from
    /// local discovery, the user, a magnet's `x.pe`, or one kept from before.
    pub fn add_known_peer(&mut self, addr: SocketAddr) {
        self.add_peer(addr, true);
    }

    /// Record a peer a tracker, the DHT or another peer named. A local
    /// address from one of those is dialled only when the user allows it,
    /// so a swarm cannot point this client at its own network
    /// (PLAN-safety.md S4).
    pub fn add_discovered_peer(&mut self, addr: SocketAddr) {
        self.add_peer(addr, false);
    }

    /// [`Session::add_discovered_peer`] for a peer found in a hybrid's v2
    /// swarm (BEP 52).
    pub fn add_discovered_v2_peer(&mut self, addr: SocketAddr) {
        if !crate::guard::dialable(addr, false) {
            return;
        }
        self.add_known_v2_peer(addr);
    }

    fn add_peer(&mut self, addr: SocketAddr, trusted: bool) {
        if self.known.len() >= MAX_KNOWN_PEERS || !crate::guard::dialable(addr, trusted) || !self.accepts(addr) {
            return;
        }
        if self.known_set.insert(addr) {
            self.known.push(addr);
        }
    }

    /// Forget a peer address, for a `ut_pex` `dropped` (FR-18).
    ///
    /// A peer that says it is leaving is removed from the dial queue, so the
    /// scheduler does not spend a connection on an address its owner has
    /// withdrawn.
    pub fn remove_known_peer(&mut self, addr: SocketAddr) {
        if self.known_set.remove(&addr) {
            self.known.retain(|a| *a != addr);
        }
        self.attempts.remove(&addr);
    }

    /// Dials currently in flight, for the status reason and the tests.
    pub fn dials_in_flight(&self) -> usize {
        self.dialing.len()
    }

    /// Peers learned from trackers and the DHT, in the order they were learned.
    ///
    /// Exposed so a caller can see what a `ut_pex` message did to the dial
    /// queue (FR-18).
    pub fn known_peers(&self) -> &[SocketAddr] {
        &self.known
    }

    /// Peers that offered `ut_pex`, with the id each wants used (BEP 10, FR-18).
    pub fn pex_peers(&self) -> Vec<(underpass_peer::PeerId, u8)> {
        self.engine.pex_peers()
    }

    /// Apply a `ut_pex` message from a peer (FR-18).
    ///
    /// `added` peers join the dial queue; `dropped` peers leave it. An
    /// already-connected peer is never re-queued, so a chatty peer cannot make
    /// the scheduler spend connections on addresses we already hold.
    ///
    /// Returns how many peers were newly added.
    pub fn apply_pex(&mut self, msg: &underpass_wire::pex::Message) -> usize {
        let mut added = 0;
        for peer in &msg.added {
            let addr = peer.to_socket();
            // Never queue our own listening address back onto ourselves: a peer
            // that echoes our endpoint back would otherwise make us dial it.
            if self.config.listen_port != 0 && addr.port() == self.config.listen_port {
                continue;
            }
            if self.is_connected(addr) {
                continue;
            }
            let before = self.known.len();
            self.add_discovered_peer(addr);
            if self.known.len() > before {
                added += 1;
            }
        }
        for peer in &msg.dropped {
            self.remove_known_peer(peer.to_socket());
        }
        added
    }

    /// True when a connection to this address is already up. `Conn.addr` is the
    /// `ip:port` string form, which is how `PeerAddr` renders a v4 endpoint.
    fn is_connected(&self, addr: SocketAddr) -> bool {
        let key = addr.to_string();
        self.conns.values().any(|c| c.addr == key)
    }

    /// Connections (and, with `dialing`, dials in flight) this torrent holds
    /// with `ip`'s address, as bans group them (PLAN-safety.md S2).
    fn conns_from(&self, ip: std::net::IpAddr, dialing: bool) -> usize {
        let key = crate::reputation::ban_key(ip);
        let same = |a: &SocketAddr| crate::reputation::ban_key(a.ip()) == key;
        let open = self
            .conns
            .values()
            .filter(|c| c.addr.parse::<SocketAddr>().is_ok_and(|a| same(&a)))
            .count();
        open + if dialing { self.dialing.iter().filter(|a| same(a)).count() } else { 0 }
    }

    /// Whether `ip` already holds as many connections to this torrent as one
    /// address may. Loopback is not limited.
    fn ip_at_limit(&self, ip: std::net::IpAddr, dialing: bool) -> bool {
        crate::guard::limited(ip) && self.conns_from(ip, dialing) >= crate::guard::conns_per_ip() as usize
    }

    /// Incoming connections this torrent holds from `ip`'s address, for the
    /// limit across torrents the listener applies.
    pub fn inbound_from(&self, ip: std::net::IpAddr) -> usize {
        let key = crate::reputation::ban_key(ip);
        self.conns
            .values()
            .filter(|c| c.learn_port)
            .filter(|c| c.addr.parse::<SocketAddr>().is_ok_and(|a| crate::reputation::ban_key(a.ip()) == key))
            .count()
    }

    /// Count misbehaviour against the address of a connection that just
    /// closed for it (PLAN-safety.md S6). A ban it causes is applied on the
    /// next pass, with the others.
    fn misbehaved(&mut self, addr: &str) {
        if let Ok(a) = addr.parse::<SocketAddr>() {
            self.engine.on_misbehaved(a.ip());
        }
    }

    /// Connect to one known peer over TCP, completing the handshake (FR-15).
    pub fn connect_outbound(&mut self, addr: SocketAddr) -> Result<ConnId, TransportError> {
        self.connect_outbound_tcp(addr)
    }

    /// Connect to one known peer over TCP.
    ///
    /// The handshake is the one blocking step per connection, and this timeout
    /// is time the whole engine spends waiting: most peers in a public swarm
    /// never answer, so it stays short (FR-26, NFR-20).
    fn connect_outbound_tcp(&mut self, addr: SocketAddr) -> Result<ConnId, TransportError> {
        if self.at_connection_limit() || !self.accepts(addr) {
            return Err(TransportError::Protocol);
        }
        let stream = underpass_net::stack().connect(addr, Duration::from_secs(5))
            .map_err(TransportError::Io)?;
        stream.set_nodelay(true).ok();
        let mut transport = TcpTransport::from_established(stream);
        transport.send_handshake(&self.local_handshake())?;
        let their_hs = transport.read_handshake()?;
        let link = transport.into_link()?;
        self.open(
            Transport::Link(Box::new(link)),
            their_hs,
            addr.to_string(),
        )
    }

    /// Note that `addr` is connected, so it is not dialled again while up and
    /// only after [`RECONNECT_AFTER`] once it drops.
    fn record_connected(&mut self, addr: SocketAddr) {
        self.attempts.insert(
            addr,
            DialRecord {
                last: Instant::now(),
                failures: 0,
            },
        );
    }

    /// Note a failed dial. A peer that keeps failing is forgotten, which frees
    /// its slot in the known list for a fresh address (NFR-26).
    fn record_failure(&mut self, addr: SocketAddr) {
        let record = self.attempts.entry(addr).or_insert(DialRecord {
            last: Instant::now(),
            failures: 0,
        });
        record.last = Instant::now();
        record.failures += 1;
        if record.failures >= MAX_DIAL_FAILURES {
            self.remove_known_peer(addr);
        }
    }

    /// Complete a handshaken connection: attach it to the engine, queue the
    /// opening exchange, and record it.
    fn open(
        &mut self,
        mut transport: Transport,
        their_hs: Vec<u8>,
        addr: String,
    ) -> Result<ConnId, TransportError> {
        if self.at_connection_limit() {
            return Err(TransportError::Protocol);
        }
        // Every connection is a counted reservation: a slot, and its buffer
        // baseline. Past either ceiling the connection is refused rather
        // than let the process grow (NFR-7, AC-5).
        let budget = underpass_budget::current();
        let refused = |what: &str| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                format!("{what} budget exhausted"),
            ))
        };
        let slot = budget
            .try_reserve_connection()
            .ok_or_else(|| refused("connection"))?;
        let Transport::Link(t) = &mut transport;
        if !t.meter(budget) {
            return Err(refused("peer buffer"));
        }
        crate::udp::note_opened(t.is_utp());
        let id = self.next_id;
        self.next_id += 1;
        self.engine.set_fast_extension(self.shared.fast_extension());
        let mut session = self.engine.new_connection();
        // The handshake names the torrent; a peer that names another one is
        // refused rather than attached to this engine (BEP 3, FR-26).
        let _ = session
            .accept_handshake(&their_hs)
            .map_err(TransportError::Wire)?;
        let socket = addr
            .parse::<SocketAddr>()
            .map_err(|_| TransportError::Protocol)?;
        // One address may hold only so many of this torrent's connections,
        // whichever side dialled (PLAN-safety.md S2).
        if self.ip_at_limit(socket.ip(), false) {
            return Err(TransportError::Protocol);
        }
        let (engine_peer, mut opening) = self.engine.add_connection(session);
        // The blocks it sends are recorded under its address, so a piece
        // that fails can be blamed on it (PLAN-banning.md).
        self.engine.set_peer_ip(engine_peer, socket.ip());
        if let std::net::IpAddr::V4(ip) = socket.ip() {
            opening.extend(self.engine.grant_allowed_fast(engine_peer, ip));
        }
        self.conns.insert(
            id,
            Conn {
                transport,
                _slot: Some(slot),
                outbox: opening,
                peer: engine_peer,
                addr: addr.clone(),
                last_active: Instant::now(),
                learn_port: false,
                saw_bitfield: false,
                sent_bitfield: true,
                asked_for_a_block: false,
                received_a_block: false,
                opening: false,
            },
        );
        self.record_connected(socket);
        Ok(id)
    }

    /// Adopt a socket from the listening endpoint: read the peer's handshake
    /// and answer it.
    ///
    /// The peer initiated, so its handshake is already on the wire: BEP 3 has
    /// the initiator send first, which is what lets one listening socket read
    /// the torrent's name before it answers (FR-23).
    fn admit_inbound(&mut self, stream: TcpStream, addr: String) -> Result<ConnId, TransportError> {
        let mut transport = TcpTransport::from_accepted(stream);
        let their_hs = transport.read_handshake()?;
        let link = transport.into_link()?;
        self.admit_handshaken(link, their_hs, addr)
    }

    /// Adopt a socket whose handshake has already been read, answering with
    /// ours for this torrent exactly once.
    ///
    /// The process's listening socket reads the handshake to learn which
    /// torrent the peer wants, so by the time the connection reaches this
    /// session the peer's bytes are already in `transport`'s buffer and must
    /// not be read again (FR-23).
    pub(crate) fn admit_handshaken(
        &mut self,
        mut transport: PeerLink,
        their_hs: Vec<u8>,
        addr: String,
    ) -> Result<ConnId, TransportError> {
        // A banned peer or one a filter refuses is turned away before our
        // handshake goes out. An address that does not parse can only be
        // checked by a filter, so it is refused only when there is one.
        let refused = match addr.parse::<SocketAddr>() {
            Ok(a) => !self.accepts(a),
            Err(_) => !self.filters.is_empty(),
        };
        if self.at_connection_limit() || refused {
            return Err(TransportError::Protocol);
        }
        // Only answer a peer that asked for this torrent: a mismatch would
        // otherwise be told it reached the right place (BEP 3, FR-26).
        let hs = underpass_wire::parse_handshake(&their_hs).map_err(TransportError::Wire)?;
        if !self.serves(hs.info_hash) {
            return Err(TransportError::Protocol);
        }
        // The reply names the swarm the peer asked for.
        transport.send_handshake(&self.local_handshake_for(hs.info_hash))?;
        let id = self.open(
            Transport::Link(Box::new(transport)),
            their_hs,
            addr,
        )?;
        // The port it listens on comes with its extension handshake, which
        // `learn_peer_port` picks up.
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.learn_port = true;
        }
        Ok(id)
    }

    /// Adopt an accepted socket as a peer connection (FR-15).
    pub fn accept_inbound(&mut self, stream: TcpStream) -> Result<ConnId, TransportError> {
        if self.at_connection_limit() {
            return Err(TransportError::Protocol);
        }
        let addr = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "inbound".to_string());
        self.admit_inbound(stream, addr)
    }

    /// The engine peer id behind a session connection id.
    pub fn peer_of_conn(&self, id: ConnId) -> underpass_peer::PeerId {
        self.conns.get(&id).map(|c| c.peer).unwrap_or(0)
    }

    /// Queue a message to a connection.
    pub fn send(&mut self, id: ConnId, msg: Message) {
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.outbox.push(msg);
        }
    }

    /// Queue a message to every connection, e.g. our bitfield.
    pub fn broadcast(&mut self, msg: Message) {
        for conn in self.conns.values_mut() {
            conn.outbox.push(msg.clone());
        }
    }

    /// Advance the session one step.
    ///
    /// Nothing here blocks: inbound and outbound connections are drained, the
    /// scheduler runs, queued writes go out, and stale peers are dropped. The
    /// engine thread calls this on its own tick (FR-13, NFR-13).
    pub fn tick(&mut self, elapsed: Duration) -> SessionReport {
        self.tick_at(elapsed, Instant::now())
    }

    /// Advance one session using the timestamp of its scheduling pass. Sessions
    /// sharing rate limits use one timestamp so the allowance refills once.
    pub fn tick_at(&mut self, elapsed: Duration, now: Instant) -> SessionReport {
        let mut report = SessionReport::default();
        // 0. Apply what the disk worker finished since the last tick.
        self.engine.poll_disk();

        // 1. Accept anything waiting on the listening socket. The listener is
        // only borrowed for the accept itself, because `accept_inbound` needs
        // `&mut self`.
        loop {
            let next = match self.listener.as_ref() {
                Some(l) => l.try_accept().ok().flatten(),
                None => None,
            };
            match next {
                Some((stream, from)) => {
                    // A blocked address, or one making attempts too fast,
                    // is closed before its handshake is read
                    // (PLAN-safety.md S5).
                    if !crate::guard::admit_attempt(from) {
                        continue;
                    }
                    let addr = from.to_string();
                    // A failed accept means the peer hung up mid-handshake, so
                    // the connection is already gone: there is nothing to
                    // report and nothing to retry.
                    if self.admit_inbound(stream, addr).is_ok() {
                        report.accepted += 1;
                    }
                }
                None => break,
            }
        }

        // 2. Collect the dials the network thread finished, then start more
        // while the torrent is short of connections. Dials run concurrently
        // off this thread, so a swarm of unreachable peers costs the engine
        // nothing; it only waits for the ones that answer (FR-26, NFR-13).
        self.collect_dials(&mut report);
        self.start_dials();

        // 3. Drain inbound messages from every connection.
        let ids: Vec<ConnId> = self.conns.keys().copied().collect();
        for id in ids {
            self.service_connection(id, &mut report);
        }
        // Verdicts from the disk worker, and those done inline, may have
        // banned a sender.
        self.engine.poll_disk();
        self.apply_bans(&mut report);

        // 3a. Tell peers about pieces finished since they last heard (BEP 3).
        // A connection opened after this point gets the whole bitfield in its
        // opening exchange, so each piece is announced exactly once per peer.
        self.engine.poll_disk();
        for (peer, block) in self.engine.take_read_blocks() {
            if let Some(id) = self.conn_for_peer(peer) {
                self.send(id, block);
            }
        }
        let fresh = self.engine.take_newly_completed();
        if !fresh.is_empty() {
            let ids: Vec<ConnId> = self.conns.keys().copied().collect();
            for id in ids {
                for piece in &fresh {
                    self.send(id, Message::Have { index: *piece });
                }
            }
            report.pieces_completed = fresh;
        }

        // 3b. Send our full bitfield to a peer that never sent one. A peer
        // that stays silent about what it has would otherwise never be asked
        // for anything. BEP 3 permits a bitfield at any time, but the peer
        // layer counts a second one as a violation, so this sends at most one
        // and only when the peer is still in its opening phase.
        let ids: Vec<ConnId> = self.conns.keys().copied().collect();
        for id in ids {
            // A super-seeded peer is shown pieces one at a time instead.
            let send_bitfield = self
                .conns
                .get(&id)
                .is_some_and(|c| !c.saw_bitfield && !c.sent_bitfield && !self.engine.hides_pieces_from(c.peer));
            if send_bitfield {
                let bits = self.engine.own_bitfield();
                if let Some(conn) = self.conns.get_mut(&id) {
                    conn.sent_bitfield = true;
                }
                // A magnet holds no pieces yet, and an empty bitfield is
                // malformed on the wire: there is nothing to announce (FR-21).
                if !bits.is_empty() {
                    self.send(id, Message::Bitfield { bits });
                }
            }
        }

        // 4. Choose who we upload to, then ask for the next blocks we want,
        // as far as the download limits allow (FR-9).
        for (peer, msg) in self.engine.poll_super_seed() {
            if let Some(id) = self.conn_for_peer(peer) {
                self.send(id, msg);
            }
        }
        for (peer, msg) in self.engine.poll_choking() {
            if let Some(id) = self.conn_for_peer(peer) {
                if let Some(conn) = self.conns.get(&id) {
                    let what = if msg == Message::choke() { "choked" } else { "unchoked" };
                    underpass_log::debug!("peer {}: {what}", conn.addr);
                }
                self.send(id, msg);
            }
        }
        self.limits.refill(now);
        let global_down = self.global.as_ref().and_then(|g| {
            g.with(|l| {
                l.refill(now);
                l.down.available()
            })
        });
        let budget = crate::rate::min_allowance(self.limits.down.available(), global_down);
        let requests = self.engine.poll_requests_within(budget);
        let asked: u64 = requests
            .iter()
            .map(|(_, m)| match m {
                Message::Request { length, .. } => u64::from(*length),
                _ => 0,
            })
            .sum();
        self.limits.down.spend(asked);
        if let Some(g) = &self.global {
            g.with(|l| l.down.spend(asked));
        }
        for (peer, msg) in requests {
            if let Some(id) = self.conn_for_peer(peer) {
                if let Some(conn) = self.conns.get_mut(&id) {
                    if !conn.asked_for_a_block {
                        conn.asked_for_a_block = true;
                        underpass_log::debug!("peer {}: asking for the first block", conn.addr);
                    }
                    conn.outbox.push(msg);
                }
            }
        }

        // 5-6. Flush every connection with queued writes.
        let ids: Vec<ConnId> = self.conns.keys().copied().collect();
        for id in ids {
            self.flush_connection(id, &mut report);
        }

        // 7. Drop peers that have gone quiet (FR-26).
        self.enforce_idle(elapsed, &mut report);

        // 8. Publish completion and ratio state (FR-10).
        let counters = self.engine.counters();
        report.downloaded_delta = counters.downloaded.saturating_sub(self.last_downloaded);
        report.uploaded_delta = counters.uploaded.saturating_sub(self.last_uploaded);
        self.last_downloaded = counters.downloaded;
        self.last_uploaded = counters.uploaded;

        if self.engine.is_complete() && !self.finished_reported {
            self.finished_reported = true;
            report.completed = true;
        }

        report.disk_fault = self.engine.take_disk_fault();
        report.pieces_durable = self.engine.take_durable();

        if let Some(limit) = self.config.ratio_limit {
            if let Some(ratio) = self.engine.ratio() {
                if ratio >= limit && !self.ratio_reported {
                    self.ratio_reported = true;
                    report.ratio_limit_reached = true;
                    // Stop the torrent: choke every peer, for good.
                    for (peer, msg) in self.engine.stop_uploading() {
                        if let Some(id) = self.conn_for_peer(peer) {
                            self.send(id, msg);
                        }
                    }
                }
            }
        }
        report
    }

    /// Attach every dial the network thread has finished since the last tick.
    fn collect_dials(&mut self, report: &mut SessionReport) {
        while let Ok(outcome) = self.dial_rx.try_recv() {
            let addr = outcome.addr;
            self.dialing.remove(&addr);
            let attached = match outcome.result {
                Ok((transport, their_hs)) => self.attach_dialled(addr, transport, their_hs),
                Err(why) => Err(why),
            };
            match attached {
                Ok(()) => {
                    report.connected += 1;
                    report.new_peers.push(addr.to_string());
                }
                Err(why) => {
                    self.record_failure(addr);
                    report.dial_failures.push((addr.to_string(), why));
                }
            }
        }
    }

    /// Close dials that finished while the torrent is not running.
    ///
    /// A paused torrent is not ticked, so a dial that completed just after
    /// the pause sat in the channel with its socket open until the torrent
    /// resumed (NFR-5). Its address may be dialled again on resume.
    pub fn discard_finished_dials(&mut self) {
        while let Ok(outcome) = self.dial_rx.try_recv() {
            self.dialing.remove(&outcome.addr);
            self.attempts.remove(&outcome.addr);
        }
    }

    /// Turn a socket whose handshakes are already exchanged into a connection.
    fn attach_dialled(
        &mut self,
        addr: SocketAddr,
        transport: PeerLink,
        their_hs: Vec<u8>,
    ) -> Result<(), String> {
        if self.is_connected(addr) {
            return Err("already connected".to_string());
        }
        // A tracker can hand back our own address; the handshake's peer id is
        // how that shows (BEP 3).
        if their_hs.get(48..68) == Some(&self.local_peer_id[..]) {
            // Never worth another try.
            self.remove_known_peer(addr);
            return Err("that is this client".to_string());
        }
        self.open(Transport::Link(Box::new(transport)), their_hs, addr.to_string())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Start dials to known peers that are due, up to [`max_half_open`] at
    /// once and never past the connection limit (FR-26).
    fn start_dials(&mut self) {
        // A dial whose connection would be refused for want of budget only
        // costs the peer a handshake (NFR-7).
        if !budget_has_room_for_a_connection() {
            return;
        }
        let wanted = self
            .config
            .max_connections
            .saturating_sub(self.conns.len() + self.dialing.len());
        let room = max_half_open().saturating_sub(self.dialing.len()).min(wanted);
        if room == 0 {
            return;
        }
        let now = Instant::now();
        let connected: HashSet<&str> = self.conns.values().map(|c| c.addr.as_str()).collect();
        let due: Vec<SocketAddr> = self
            .known
            .iter()
            .copied()
            .filter(|a| self.accepts(*a) && !self.dialing.contains(a) && !self.ip_at_limit(a.ip(), true))
            .filter(|a| self.attempts.get(a).is_none_or(|r| r.ready(now)))
            .filter(|a| !connected.contains(a.to_string().as_str()))
            .take(room)
            .collect();
        for addr in due {
            let record = self.attempts.entry(addr).or_insert(DialRecord {
                last: now,
                failures: 0,
            });
            record.last = now;
            let failures = record.failures;
            let utp = crate::udp::dial_over_utp(failures);
            let mode = self.shared.encryption();
            let handshake = self.local_handshake_for(self.dial_hash(addr, failures));
            if crate::net::spawn_dial_over(addr, handshake, self.dial_tx.clone(), utp, mode) {
                self.dialing.insert(addr);
            } else {
                self.record_failure(addr);
            }
        }
        // History for addresses no longer known (inbound peers, forgotten
        // failures) is dropped so the map stays as small as the known list.
        if self.attempts.len() > self.known.len() + self.conns.len() + max_half_open() {
            let known = &self.known_set;
            let dialing = &self.dialing;
            self.attempts
                .retain(|a, _| known.contains(a) || dialing.contains(a));
        }
        if self.v2_known.len() > self.known_set.len() {
            let known = &self.known_set;
            self.v2_known.retain(|a| known.contains(a));
        }
    }

    fn conn_for_peer(&self, peer: underpass_peer::PeerId) -> Option<ConnId> {
        self.conns
            .iter()
            .find(|(_, c)| c.peer == peer)
            .map(|(id, _)| *id)
    }



    /// Read whatever a connection has ready and feed it to the engine.
    fn service_connection(&mut self, id: ConnId, report: &mut SessionReport) {
        loop {
            let read = match self.conns.get_mut(&id) {
                Some(conn) => conn.transport.try_read_message(),
                None => return,
            };
            let peer = match self.conns.get(&id) {
                Some(c) => c.peer,
                None => return,
            };
            match read {
                Ok(Some(msg)) => {
                    let addr = self.conns.get(&id).map(|c| c.addr.clone()).unwrap_or_default();
                    if let Some(conn) = self.conns.get_mut(&id) {
                        conn.last_active = Instant::now();
                        if matches!(
                            msg,
                            Message::Bitfield { .. }
                                | Message::Have { .. }
                                | Message::HaveAll
                                | Message::HaveNone
                        ) {
                            conn.saw_bitfield = true;
                        }
                    }
                    // Control messages are what explains a connection that is
                    // up but idle; the block traffic (request/piece) is left
                    // out so the log stays readable at 4 Hz.
                    if matches!(
                        msg,
                        Message::Choke { .. }
                            | Message::Interested { .. }
                            | Message::Bitfield { .. }
                            | Message::HaveAll
                            | Message::HaveNone
                            | Message::AllowedFast { .. }
                            | Message::RejectRequest { .. }
                            | Message::SuggestPiece { .. }
                            | Message::Port { .. }
                            | Message::ExtendedUnknown { .. }
                    ) {
                        underpass_log::debug!("peer {addr}: {msg}");
                    }
                    if matches!(msg, Message::Piece { .. }) {
                        let first = self
                            .conns
                            .get(&id)
                            .is_some_and(|c| !c.received_a_block);
                        if first {
                            if let Some(conn) = self.conns.get_mut(&id) {
                                conn.received_a_block = true;
                            }
                            underpass_log::debug!("peer {addr}: first block received");
                        }
                    }
                    let (replies, close) = self.engine.on_peer_message(peer, msg);
                    if let Some(conn) = self.conns.get_mut(&id) {
                        conn.outbox.extend(replies);
                    }
                    self.learn_peer_port(id);
                    if let Some(why) = close {
                        if let Some(conn) = self.conns.remove(&id) {
                            self.engine.remove_connection(conn.peer);
                            if why == underpass_peer::Disconnect::Protocol {
                                self.misbehaved(&conn.addr);
                            }
                            report.dropped.push((conn.addr.clone(), why.as_str().to_string()));
                        }
                        return;
                    }
                }
                Ok(None) => return, // nothing queued
                Err(e) => {
                    if let Some(conn) = self.conns.remove(&id) {
                        self.engine.remove_connection(conn.peer);
                        // A frame we could not make sense of is the peer's
                        // fault; a closed or failed socket is nobody's.
                        if matches!(e, TransportError::Protocol | TransportError::Oversized(_) | TransportError::Wire(_)) {
                            self.misbehaved(&conn.addr);
                        }
                        // The concrete error, so a drop is diagnosable.
                        report.dropped.push((conn.addr, e.to_string()));
                    }
                    return;
                }
            }
        }
    }

    /// Once a peer that connected to us has said which port it listens on,
    /// remember that address so it can be dialled back (FR-15, FR-23).
    fn learn_peer_port(&mut self, id: ConnId) {
        let Some(conn) = self.conns.get(&id).filter(|c| c.learn_port) else {
            return;
        };
        let Some(port) = self.engine.peer_listen_port(conn.peer) else {
            return;
        };
        let ip = conn.transport.peer_addr().map(|a| a.ip());
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.learn_port = false;
        }
        if let Some(ip) = ip {
            self.add_known_peer(SocketAddr::new(ip, port));
        }
    }

    /// Write queued messages to a connection.
    ///
    /// The transport's own buffer is drained first, then queued messages are
    /// handed to it only while it holds less than [`send_high_water`]. A slow
    /// peer therefore keeps its backlog as messages, not as bytes, and stops
    /// taking more once the socket stops draining.
    ///
    /// Uploads go last and only into the room left: each block is read from
    /// disk as the socket takes the one before, so a slow peer's backlog
    /// stays a list of requests in the engine rather than blocks in memory
    /// (FR-15, NFR-7).
    fn flush_connection(&mut self, id: ConnId, report: &mut SessionReport) {
        let result = (|| {
            let conn = self.conns.get_mut(&id)?;
            if let Err(e) = conn.transport.flush_pending() {
                return Some(e.to_string());
            }
            let mut handed = 0;
            for msg in &conn.outbox {
                if conn.transport.pending_len() >= send_high_water() {
                    break;
                }
                match conn.transport.send_message(msg) {
                    Ok(true) => handed += 1,
                    // No buffer budget now: the rest waits for a later tick.
                    Ok(false) => break,
                    Err(e) => return Some(e.to_string()),
                }
            }
            conn.outbox.drain(..handed);
            if !conn.outbox.is_empty() || conn.opening {
                return None;
            }
            // Blocks still being read count as sent: they are on their way.
            while conn.transport.pending_len() + self.engine.reading_bytes(conn.peer) < send_high_water() {
                // Room first, so a block is only read from disk once it has
                // somewhere to go.
                let Some(length) = self.engine.next_upload_len(conn.peer) else {
                    break;
                };
                // The upload limits come before the room: a block that may
                // not go out yet is not read (FR-9).
                let bytes = u64::from(length);
                let global_allows = self
                    .global
                    .as_ref()
                    .is_none_or(|g| g.with(|l| l.up.allows(bytes)));
                if !self.limits.up.allows(bytes) || !global_allows {
                    break;
                }
                let reading = self.engine.reading_bytes(conn.peer);
                if !conn.transport.reserve_room(reading + length as usize + PIECE_HEADER) {
                    break;
                }
                if self.engine.reads_on_worker() {
                    // Read on the disk worker; the block joins the outbox
                    // when it is back (PLAN-architecture.md A3).
                    if self.engine.start_upload_read(conn.peer).is_none() {
                        break;
                    }
                } else {
                    let Some(msg) = self.engine.next_upload(conn.peer) else {
                        break;
                    };
                    match conn.transport.send_message(&msg) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(e) => return Some(e.to_string()),
                    }
                }
                self.limits.up.spend(bytes);
                if let Some(g) = &self.global {
                    g.with(|l| l.up.spend(bytes));
                }
                conn.last_active = Instant::now();
                report.blocks_uploaded += 1;
            }
            None
        })();
        if let Some(why) = result {
            // Detach the peer from the engine as well as the session: left
            // registered, its requested blocks stayed assigned to a peer that
            // would never send them, so that piece never completed.
            if let Some(conn) = self.conns.remove(&id) {
                self.engine.remove_connection(conn.peer);
                report.dropped.push((conn.addr, format!("write failed: {why}")));
            }
        }
    }

    /// Drop connections that have been silent past the idle limit (FR-26).
    fn enforce_idle(&mut self, elapsed: Duration, report: &mut SessionReport) {
        let now = Instant::now();
        let limit = self.config.idle_timeout;
        let stale: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, c)| now.saturating_duration_since(c.last_active) + elapsed > limit)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(conn) = self.conns.remove(&id) {
                self.engine.remove_connection(conn.peer);
                report.dropped.push((conn.addr, "timeout".to_string()));
            }
        }
        // A peer that keeps our requests and never answers one holds blocks
        // other peers could send (PLAN-safety.md S6).
        let stalled: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, c)| self.engine.peer_stalled(c.peer))
            .map(|(id, _)| *id)
            .collect();
        for id in stalled {
            if let Some(conn) = self.conns.remove(&id) {
                self.engine.remove_connection(conn.peer);
                self.misbehaved(&conn.addr);
                report.dropped.push((conn.addr, "it never answered our requests".to_string()));
            }
        }
    }

    /// Set this torrent's speed limits in bytes per second; `None` is no
    /// limit (FR-9).
    pub fn set_limits(&mut self, down: Option<u64>, up: Option<u64>) {
        self.limits.down.set_rate(down);
        self.limits.up.set_rate(up);
    }

    /// This torrent's speed limits, as set.
    pub fn limits(&self) -> (Option<u64>, Option<u64>) {
        (self.limits.down.rate(), self.limits.up.rate())
    }

    /// Draw on limits shared with every other torrent as well (FR-9).
    pub fn set_global_limits(&mut self, global: crate::rate::SharedLimits) {
        self.global = Some(global);
    }

    /// Close every connection.
    ///
    /// The peers were closed by us, not lost, so they may be dialled again as
    /// soon as the torrent resumes rather than after the reconnect wait.
    /// Retire all connections and outstanding dial results after an interface change.
    pub fn reset_network(&mut self) {
        self.close_all();
        (self.dial_tx,self.dial_rx) = std::sync::mpsc::channel();
        self.dialing.clear();
        self.attempts.clear();
    }

    ///
    /// The disk worker is given up to [`crate::DISK_SETTLE`] to finish and
    /// sync this torrent's pieces first, so the files are quiet when the
    /// caller moves, checks or closes them. The answers stay in the engine
    /// for [`TorrentEngine::take_durable`](crate::TorrentEngine::take_durable).
    pub fn close_all(&mut self) {
        self.engine.settle_disk(crate::DISK_SETTLE);
        for (_, conn) in self.conns.drain() {
            self.engine.remove_connection(conn.peer);
            if let Ok(addr) = conn.addr.parse::<SocketAddr>() {
                self.attempts.remove(&addr);
            }
        }
    }

    /// Keep the totals when reopening the same torrent with new file settings.
    pub fn inherit_counters(&mut self, previous: &Self) {
        let counters = previous.engine.counters();
        self.last_downloaded = counters.downloaded;
        self.last_uploaded = counters.uploaded;
        self.engine.set_counters(counters);
    }
}
