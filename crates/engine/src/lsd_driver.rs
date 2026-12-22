//! The LSD driver: owns the multicast socket and turns LAN announces into
//! peers (FR-19).
//!
//! This follows the same shape as the DHT driver in `dht_driver.rs`: a plain
//! `std::net` socket driven from the engine thread's own tick, so LSD costs no
//! thread of its own (NFR-13). The one thing `std` cannot express is joining a
//! multicast group, so the socket comes from `socket2`, which wraps the WinSock
//! `IP_ADD_MEMBERSHIP` call. Using a crate for that is the cheaper and safer
//! path than hand-rolling the option bytes (C-3, D-14).
//!
//! Three details of BEP 14 shape the behaviour here:
//!
//! - **The peer address is the datagram's source, never the `Port` header.** A
//!   client behind NAT announces a private address it cannot be reached at, so
//!   BEP 14 resolves the contact from the packet source and substitutes its own
//!   port for the header value.
//! - **The cookie filters our own announce.** Multicast loopback delivers a
//!   client's own packet straight back to it, and without the cookie the client
//!   would discover itself as a peer and try to connect to itself.
//! - **Announce at most once a minute.** BEP 14 sets a 5-minute cadence per
//!   listening interface and separately warns against more than one announce
//!   per minute on a large network; the tighter limit is the binding one.

use underpass_core::lsd;
use underpass_core::PeerAddr;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Instant;

/// How the driver is configured.
#[derive(Debug, Clone, Copy)]
pub struct LsdConfig {
    /// The port to announce as reachable for inbound peer connections.
    pub port: u16,
    /// Whether LSD runs at all. This is the user setting FR-19 requires and the
    /// single external-connectivity switch NFR-36 names.
    pub enabled: bool,
    /// The local address to announce from. `None` binds the wildcard address,
    /// which on a multi-homed host is how the announce reaches the LAN.
    pub local_addr: Option<IpAddr>,
}

impl Default for LsdConfig {
    fn default() -> Self {
        Self {
            port: 0,
            enabled: true,
            local_addr: None,
        }
    }
}

/// Counters for the status bar and the log (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LsdStats {
    /// Announces this client has sent.
    pub announces_sent: u64,
    /// Well-formed announces received from other clients.
    pub announces_received: u64,
    /// Datagrams dropped without producing a peer.
    pub malformed_dropped: u64,
    /// Announces recognised as our own multicast loopback and ignored.
    pub self_echoes: u64,
    /// Peers handed to the engine since startup.
    pub peers_found: u32,
    /// True once the multicast group is joined.
    pub joined: bool,
}

/// The largest peer list a single announce can contribute.
///
/// An announce may carry many infohashes, and each is a separate peer
/// opportunity. Capping the set keeps a single packet from queueing an unbounded
/// number of dials (§5.2, NFR-8).
const MAX_HASHES_PER_PACKET: usize = 16;

/// Owns the LSD socket, pumping it from the engine thread.
pub struct LsdDriver {
    socket: Option<UdpSocket>,
    config: LsdConfig,
    /// Peers found but not yet consumed by the engine, with the infohash that
    /// earned them, so a peer is only queued for a torrent that wants it.
    found: Vec<([u8; 20], PeerAddr)>,
    /// Infohashes this client is participating in and should announce.
    active: Vec<[u8; 20]>,
    /// Our own announce cookie, for filtering multicast loopback.
    cookie: Vec<u8>,
    /// When the next announce is due (BEP 14: at most one per minute).
    next_announce: Option<Instant>,
    started: bool,
    stats: LsdStats,
    /// Why the socket is absent, for the log.
    socket_error: Option<String>,
}

impl LsdDriver {
    /// Build a driver. The socket is bound lazily on the first `start`, so
    /// constructing a driver cannot fail.
    pub fn new(config: LsdConfig) -> Self {
        Self {
            socket: None,
            config,
            found: Vec::new(),
            active: Vec::new(),
            cookie: make_cookie(),
            next_announce: None,
            started: false,
            stats: LsdStats::default(),
            socket_error: None,
        }
    }

    /// A driver that does nothing, used when LSD is disabled by the user's
    /// setting (FR-19, NFR-36).
    pub fn disabled() -> Self {
        Self::new(LsdConfig {
            enabled: false,
            ..Default::default()
        })
    }

    /// Whether LSD is enabled by configuration.
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// True once the group is joined and announces are going out.
    pub fn is_running(&self) -> bool {
        self.stats.joined
    }

    pub fn stats(&self) -> LsdStats {
        self.stats
    }

    /// True when the socket could not be joined, with the reason.
    pub fn socket_error(&self) -> Option<&str> {
        self.socket_error.as_deref()
    }

    /// The cookie this client stamps on its own announces.
    pub fn cookie(&self) -> &[u8] {
        &self.cookie
    }

    /// Join the group and send the first announce.
    pub fn start(&mut self) {
        if !self.config.enabled || self.started {
            return;
        }
        self.started = true;

        match bind_group_socket(self.config.local_addr) {
            Ok(socket) => {
                if let Err(e) = socket.join_multicast_v4(&lsd::GROUP_V4, &Ipv4Addr::UNSPECIFIED) {
                    // A host without multicast routing (a VPN, a container, a
                    // locked-down firewall) is a normal condition, not a fatal
                    // error: the tracker and DHT still work.
                    underpass_log::warn!("LSD could not join the multicast group: {e}");
                    self.socket_error = Some(e.to_string());
                    return;
                }
                // Loopback delivery is what makes the cookie necessary: without
                // it a client never sees its own announce and never learns why.
                socket.set_multicast_loop_v4(true).ok();
                // BEP 14 notes the group has a broader scope than LAN-local
                // implementations may want, so the TTL is left at 1 to keep
                // announces on the local segment.
                socket.set_multicast_ttl_v4(1).ok();
                // Non-blocking, so the drain never waits on the engine
                // thread (NFR-13). A 1 ms read timeout waited a whole
                // Windows timer tick, about 15 ms, on every pass.
                socket.set_nonblocking(true).ok();
                underpass_log::startup!("LSD joined {}/{}", lsd::GROUP_V4, lsd::PORT);
                self.socket = Some(socket);
                self.stats.joined = true;
                self.announce_now();
            }
            Err(e) => {
                underpass_log::warn!("the LSD socket could not bind: {e}");
                self.socket_error = Some(e.to_string());
            }
        }
    }

    /// Register an infohash this client participates in, so it is announced
    /// (FR-19). A torrent that is removed is unregistered with
    /// [`LsdDriver::remove_infohash`].
    pub fn add_infohash(&mut self, info_hash: [u8; 20]) {
        if !self.active.contains(&info_hash) {
            self.active.push(info_hash);
        }
    }

    /// Stop announcing an infohash, for a torrent that was removed or paused.
    pub fn remove_infohash(&mut self, info_hash: &[u8; 20]) {
        self.active.retain(|h| h != info_hash);
    }

    /// The infohashes currently being announced.
    pub fn active_infohashes(&self) -> &[[u8; 20]] {
        &self.active
    }

    /// Send an announce now, if one is due and the socket is up.
    ///
    /// BEP 14 allows several infohashes per packet, so a client with many
    /// torrents does not need one packet each.
    fn announce_due(&mut self) {
        if self.socket.is_none() || self.active.is_empty() {
            return;
        }
        let now = Instant::now();
        if let Some(next) = self.next_announce {
            if now < next {
                return;
            }
        }
        self.next_announce = Some(now + lsd::ANNOUNCE_INTERVAL);
        self.send_announce();
    }

    /// Announce immediately, bypassing the interval. Exposed for a torrent that
    /// has just started, which should be findable straight away.
    pub fn announce_now(&mut self) {
        self.next_announce = Some(Instant::now() + lsd::ANNOUNCE_INTERVAL);
        self.send_announce();
    }

    fn send_announce(&mut self) {
        let Some(socket) = self.socket.as_ref() else {
            return;
        };
        // Port 0 means we are not listening for inbound peers, so there is
        // nothing to announce: a peer that dialled it would fail.
        if self.config.port == 0 {
            return;
        }
        if self.active.is_empty() {
            return;
        }

        let group = SocketAddr::from((lsd::GROUP_V4, lsd::PORT));
        let mut sent = 0u64;
        // One packet per batch, capped so the datagram stays under the MTU
        // (BEP 14). `encode_many` refuses a batch that would not fit, so the
        // batch is sized to what is known to fit and the rest follows.
        for batch in self.active.chunks(MAX_HASHES_PER_PACKET) {
            let Some(payload) = lsd::encode_many(batch, self.config.port, &self.cookie) else {
                continue;
            };
            if socket.send_to(&payload, group).is_ok() {
                sent += 1;
            }
        }
        if sent > 0 {
            self.stats.announces_sent += sent;
            underpass_log::debug!(
                "LSD announced {} infohash(es) for port {}",
                self.active.len(),
                self.config.port
            );
        }
    }

    /// Run one LSD step: read arrivals and send an announce when one is due.
    ///
    /// The engine calls this on its own tick. Reads are non-blocking, so the
    /// engine thread is never held up by the LAN (NFR-13).
    pub fn pump(&mut self) {
        if !self.config.enabled || self.socket.is_none() {
            return;
        }
        self.read_arrivals();
        self.announce_due();
    }

    /// Drain whatever the group has delivered.
    fn read_arrivals(&mut self) {
        // The buffer is the codec's own limit plus a little slack, so a
        // datagram is either parsed whole or refused by the size check.
        let mut buf = [0u8; lsd::MAX_ANNOUNCE_BYTES + 64];
        loop {
            let Some(socket) = self.socket.as_ref() else {
                return;
            };
            let (n, from) = match socket.recv_from(&mut buf) {
                Ok(v) => v,
                // A timeout is the normal end of the drain, so this is where
                // the loop stops rather than an error to report.
                Err(_) => return,
            };
            self.handle_datagram(&buf[..n], from);
        }
    }

    fn handle_datagram(&mut self, data: &[u8], from: SocketAddr) {
        let announce = match lsd::decode(data) {
            Ok(a) => a,
            Err(_) => {
                // Not every client on the segment speaks BEP 14, and a stray
                // multicast datagram is not an error worth logging loudly.
                self.stats.malformed_dropped += 1;
                return;
            }
        };

        // Our own announce, looped back by the multicast group.
        if announce.is_own_echo(&self.cookie) {
            self.stats.self_echoes += 1;
            return;
        }

        self.stats.announces_received += 1;

        // BEP 14: the contact address is the datagram source. The announced
        // port is a hint the sender cannot be trusted on, so the source port
        // that delivered the packet is used instead. A multicast sender's
        // source port is ephemeral, which would make the peer undialable, so
        // the peer is only queued when the packet came from the local segment
        // with a usable port.
        let source_port = from.port();
        let Some(peer) = peer_from_source(from.ip(), source_port, self.config.port) else {
            return;
        };

        // Cap the hashes one packet can contribute, so a single announce
        // cannot queue an unbounded number of dials (NFR-8).
        for hash in announce.infohashes.iter().take(MAX_HASHES_PER_PACKET) {
            if !self.active.contains(hash) {
                // An announce for a torrent we are not participating in is
                // ignored rather than queued (FR-25).
                continue;
            }
            self.queue(*hash, peer);
        }
    }

    /// Record a discovered peer, keeping one entry per (torrent, address).
    fn queue(&mut self, info_hash: [u8; 20], peer: PeerAddr) {
        if self.found.iter().any(|(h, p)| *h == info_hash && *p == peer) {
            return;
        }
        self.found.push((info_hash, peer));
        self.stats.peers_found += 1;
    }

    /// Drain the peers discovered since the last call, for the engine to
    /// connect to (FR-25).
    pub fn take_peers(&mut self) -> Vec<([u8; 20], PeerAddr)> {
        std::mem::take(&mut self.found)
    }

    /// The peers currently queued, for inspection.
    pub fn queued(&self) -> &[([u8; 20], PeerAddr)] {
        &self.found
    }

    /// Stop LSD and release the socket.
    pub fn shutdown(&mut self) {
        self.socket = None;
        self.stats.joined = false;
        self.started = false;
    }
}

/// The peer address a datagram source implies.
///
/// A peer is usable when it is on the local segment and the packet arrived on a
/// port we can dial. The announced `Port` header is deliberately not used: a
/// client behind NAT announces a port its peers cannot reach, and trusting it
/// would queue dials that always fail.
fn peer_from_source(ip: IpAddr, _source_port: u16, announced_port: u16) -> Option<PeerAddr> {
    // The address comes from the datagram source and the port from the announce.
    // The source port is deliberately ignored: a multicast sender's source port
    // is ephemeral and reusing it would produce a peer nobody can dial. A peer
    // that announces port 0 is not listening, so it is not queued.
    if announced_port == 0 {
        return None;
    }
    // Loopback and link-local sources are not real LAN peers. An IPv6 link-local
    // address without its scope is likewise not routable.
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => None,
        IpAddr::V6(v6) if v6.is_loopback() => None,
        _ => Some(PeerAddr::from_socket(SocketAddr::new(ip, announced_port))),
    }
}

/// Bind a UDP socket able to join the multicast group.
///
/// `std::net::UdpSocket` cannot join a group, so this builds the socket through
/// `socket2`, which exposes the WinSock option, and hands back the standard
/// socket type the rest of the driver reads from.
fn bind_group_socket(local: Option<IpAddr>) -> std::io::Result<UdpSocket> {
    let ip = local.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    underpass_net::stack().udp_bind(SocketAddr::new(ip,0),true)
}

/// A cookie for filtering our own announce out of multicast loopback (BEP 14).
///
/// It is opaque and per-run; nothing about it is security-relevant, its only
/// job is to be recognisable to this client and to no one else.
fn make_cookie() -> Vec<u8> {
    // Derived from the process id and a clock reading: enough to be unique
    // between two clients on one machine without a random source.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64) << 32;
    // Hex, not raw bytes: the announce is an HTTP-shaped *text* message, so a
    // cookie carrying a byte above 0x7F would make the whole packet
    // non-UTF-8 and the sender would silently fail to parse its own loopback.
    format!("{seed:016x}").into_bytes()
}

/// The set of infohashes a client participates in, used to keep announces
/// deduplicated as torrents come and go.
pub type ActiveHashes = HashSet<[u8; 20]>;

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> [u8; 20] {
        [byte; 20]
    }

    #[test]
    fn a_disabled_driver_does_nothing() {
        // FR-19: the user setting must actually stop LSD, not merely quieten it.
        let mut d = LsdDriver::disabled();
        d.start();
        assert!(!d.is_enabled());
        assert!(!d.is_running());
        d.pump();
        assert_eq!(d.take_peers(), vec![], "a disabled driver finds nothing");
        assert_eq!(d.stats().announces_sent, 0);
    }

    #[test]
    fn an_unstarted_driver_pumps_without_a_socket() {
        let mut d = LsdDriver::new(LsdConfig::default());
        // Pumping before start must not panic: the loop can construct a driver
        // and only start it later.
        d.pump();
        assert_eq!(d.take_peers().len(), 0);
    }

    #[test]
    fn a_torrent_with_no_port_is_not_announced() {
        // Nothing to dial means nothing to announce, so the peer is not queued.
        assert!(peer_from_source(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9)), 5000, 0).is_none());
    }

    #[test]
    fn a_loopback_source_is_not_treated_as_a_lan_peer() {
        // Our own announce arrives from loopback on some stacks, and treating
        // it as a peer would make the client dial itself.
        assert!(peer_from_source(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            5000,
            6881
        )
        .is_none());
        assert!(peer_from_source(
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            5000,
            6881
        )
        .is_none());
    }

    #[test]
    fn a_lan_source_becomes_a_peer_at_the_announced_port() {
        // BEP 14: the address comes from the datagram source, the port from
        // the announce, because that is the peer's listening port.
        let peer =
            peer_from_source(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), 40000, 6881)
                .expect("a LAN source is usable");
        assert_eq!(peer.to_socket().to_string(), "192.168.1.42:6881");
    }

    #[test]
    fn a_peer_is_queued_once_per_torrent() {
        let mut d = LsdDriver::new(LsdConfig {
            enabled: false,
            ..Default::default()
        });
        let p = PeerAddr::from_socket("192.168.1.7:6881".parse().unwrap());
        d.queue(hash(1), p);
        d.queue(hash(1), p);
        assert_eq!(d.queued().len(), 1, "a repeat announce adds nothing");
        // The same peer for a different torrent is a different queue entry.
        d.queue(hash(2), p);
        assert_eq!(d.queued().len(), 2);
    }

    #[test]
    fn an_announce_for_an_unknown_torrent_is_ignored() {
        // FR-25: peers learned for one torrent must not leak into another.
        let mut d = LsdDriver::new(LsdConfig {
            enabled: false,
            ..Default::default()
        });
        let payload = lsd::encode(&hash(0xAB), 6881, b"other-client").unwrap();
        d.active.push(hash(0x11));
        d.handle_datagram(
            &payload,
            "192.168.1.20:51000".parse().unwrap(),
        );
        assert!(
            d.queued().is_empty(),
            "a peer for a torrent we do not have is not queued"
        );
    }

    #[test]
    fn an_announce_for_a_known_torrent_yields_a_peer() {
        let mut d = LsdDriver::new(LsdConfig {
            enabled: false,
            port: 6881,
            ..Default::default()
        });
        d.active.push(hash(0x11));
        let payload = lsd::encode(&hash(0x11), 6881, b"other-client").unwrap();
        d.handle_datagram(&payload, "192.168.1.21:51000".parse().unwrap());
        assert_eq!(d.queued().len(), 1);
        assert_eq!(d.queued()[0].0, hash(0x11));
        assert_eq!(d.stats().peers_found, 1);
        // Draining hands them over exactly once.
        assert_eq!(d.take_peers().len(), 1);
        assert!(d.take_peers().is_empty(), "a second drain is empty");
    }

    #[test]
    fn our_own_announce_is_not_taken_as_a_peer() {
        // Multicast loopback delivers our own packet back; the cookie is what
        // stops us dialling ourselves.
        let mut d = LsdDriver::new(LsdConfig {
            enabled: false,
            ..Default::default()
        });
        d.active.push(hash(0x11));
        let payload = lsd::encode(&hash(0x11), 6881, d.cookie()).unwrap();
        d.handle_datagram(&payload, "192.168.1.99:51000".parse().unwrap());
        assert!(d.queued().is_empty(), "our own announce is not a peer");
        assert_eq!(d.stats().self_echoes, 1);
    }

    #[test]
    fn a_malformed_datagram_is_counted_not_queued() {
        // NFR-26: a bad packet is dropped without touching the peer queue.
        let mut d = LsdDriver::new(LsdConfig {
            enabled: false,
            ..Default::default()
        });
        d.handle_datagram(b"not an announce", "192.168.1.30:51000".parse().unwrap());
        assert!(d.queued().is_empty());
        assert_eq!(d.stats().malformed_dropped, 1);
        assert_eq!(d.stats().announces_received, 0);
    }

    #[test]
    fn infohash_registration_deduplicates_and_removes() {
        let mut d = LsdDriver::disabled();
        d.add_infohash(hash(1));
        d.add_infohash(hash(1));
        d.add_infohash(hash(2));
        assert_eq!(d.active_infohashes().len(), 2);
        d.remove_infohash(&hash(1));
        assert_eq!(d.active_infohashes(), &[hash(2)]);
    }
}