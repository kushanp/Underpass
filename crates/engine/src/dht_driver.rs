//! The DHT driver: owns the socket and pumps the client from the engine
//! thread (FR-17).
//!
//! The driver is the bridge between the network and the engine. It holds a
//! current-thread Tokio runtime so the DHT's async socket work happens on the
//! engine thread that already exists, rather than adding a thread of its own
//! (NFR-13). Every public method takes `&mut self` and is called from the
//! engine loop, so the DHT never runs concurrently with the engine's state.

use underpass_dht::{Dht, NodeId, Outbox};
use std::net::SocketAddr;
use underpass_core::PeerAddr;
use std::time::Duration;

/// How the driver is configured.
#[derive(Debug, Clone, Copy)]
pub struct DhtConfig {
    /// The local port to listen on for DHT traffic.
    pub port: u16,
    /// Whether the DHT runs at all (FR-35: one setting disables it).
    pub enabled: bool,
    /// How long to wait between DHT ticks.
    pub tick: Duration,
    /// Whether to bind the listening socket. A client with no port forwarded
    /// can still query, it just cannot be found (FR-24).
    pub listen: bool,
    /// The node id this install keeps; `None` makes a new random one.
    pub node_id: Option<[u8; 20]>,
}

impl Default for DhtConfig {
    fn default() -> Self {
        Self {
            port: 0,
            enabled: true,
            tick: Duration::from_millis(500),
            listen: true,
            node_id: None,
        }
    }
}

/// Counters for the status bar and the log (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DriverStats {
    pub peers_found: u32,
    pub nodes_known: u32,
    pub malformed_dropped: u64,
    pub bootstrapped: bool,
}

/// Found peers held for the engine at most; it drains them every tick.
const MAX_UNCLAIMED: usize = 2000;

/// Owns the DHT client and its socket, pumping both from the engine thread.
pub struct DhtDriver {
    client: Dht,
    socket: Option<underpass_net::PacketSocket>,
    /// The listen port's UDP socket, shared with µTP, when the DHT runs on
    /// it; then `socket` is unused (FR-16, FR-17).
    shared: Option<std::sync::Arc<crate::udp::Endpoint>>,
    config: DhtConfig,
    /// Peers the driver has found but the engine has not yet consumed, each
    /// with the info hash it was found for (FR-25).
    found: Vec<(NodeId, PeerAddr)>,
    /// Lookups the engine has asked for, as (info hash, remaining rounds).
    lookups: Vec<(NodeId, u8)>,
    /// Set once the bootstrap query has gone out.
    bootstrapped: bool,
    /// Set once `start` has run, so a second call is a no-op.
    started: bool,
    /// Why the socket is absent, for the log.
    socket_error: Option<String>,
}

impl DhtDriver {
    /// Build a driver. The socket is bound lazily on the first `start`, so
    /// constructing a driver cannot fail.
    pub fn new(config: DhtConfig) -> Self {
        Self {
            client: config.node_id.map_or_else(Dht::new, Dht::with_id),
            socket: None,
            shared: None,
            config,
            found: Vec::new(),
            lookups: Vec::new(),
            bootstrapped: false,
            started: false,
            socket_error: None,
        }
    }

    /// A driver that does nothing, used when the DHT is disabled (FR-35).
    pub fn disabled() -> Self {
        Self::new(DhtConfig {
            enabled: false,
            ..Default::default()
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// True once the bootstrap query has been issued.
    pub fn is_bootstrapped(&self) -> bool {
        self.bootstrapped
    }

    /// The driver's own node id, for the log and the RPC surface.
    pub fn node_id(&self) -> NodeId {
        *self.client.self_id()
    }

    /// The node id, once, after it moved to match our address (BEP 42), so
    /// the owner can save it.
    pub fn take_id_change(&mut self) -> Option<NodeId> {
        self.client.take_id_change()
    }

    /// The node id as hex, for a log line or the health endpoint.
    pub fn node_id_hex(&self) -> String {
        self.node_id()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// The DHT client's own counters: queries, responses, and errors, which
    /// is what tells a silent network from nodes that refuse us (§5.4).
    pub fn counters(&self) -> underpass_dht::client::DhtCounters {
        self.client.counters()
    }

    pub fn stats(&self) -> DriverStats {
        let c = self.client.counters();
        DriverStats {
            peers_found: self.found.len() as u32,
            nodes_known: self.client.table().contact_count() as u32,
            malformed_dropped: c.malformed_dropped,
            bootstrapped: self.bootstrapped,
        }
    }

    /// Bring the socket up and issue the bootstrap query.
    ///
    /// `bootstrap_nodes` are already-resolved addresses: name resolution
    /// happens at startup, off the tick, so this never blocks (NFR-13).
    pub fn start(&mut self, bootstrap_nodes: Vec<(NodeId, PeerAddr)>) {
        if !self.config.enabled || self.started {
            return;
        }
        // The socket is a plain `std::net` socket rather than a Tokio one. The
        // engine thread is synchronous and a UDP read with a short timeout
        // never waits, so no async runtime is needed at all. That also keeps
        // the driver usable outside a Tokio context, which an embedded runtime
        // could not be.
        if self.config.listen {
            self.shared = crate::udp::endpoint(self.config.port);
        }
        if self.config.listen && self.shared.is_none() {
            match underpass_net::stack().packets(SocketAddr::from((
                std::net::Ipv4Addr::UNSPECIFIED,
                self.config.port,
            ))) {
                Ok(socket) => {
                    // Non-blocking, so a read with nothing waiting returns at
                    // once. A read timeout would not do: on Windows even 1 ms
                    // waits a whole timer tick, about 15 ms, every pass.
                    socket.set_nonblocking(true).ok();
                    self.socket = Some(socket);
                }
                Err(e) => {
                    // A taken port is worth reporting but not fatal: the
                    // client can still query the DHT.
                    underpass_log::warn!("the DHT socket could not bind: {e}");
                    self.socket_error = Some(e.to_string());
                }
            }
        }

        for (id, addr) in bootstrap_nodes {
            self.client.bootstrap_add(id, addr);
        }
        self.started = true;
        self.issue_bootstrap();
    }

    /// Send the bootstrap queries.
    fn issue_bootstrap(&mut self) {
        let sent = self.client.bootstrap();
        if sent.is_empty() {
            underpass_log::info!("the DHT has no bootstrap nodes yet");
            return;
        }
        let count = sent.len();
        self.flush_list(sent);
        self.bootstrapped = true;
        underpass_log::info!("DHT bootstrap sent to {count} node(s)");
    }

    /// Write a list of datagrams to the socket.
    fn flush_list(&self, mut list: Vec<(SocketAddr, Vec<u8>)>) {
        if let Some(shared) = &self.shared {
            for (to, bytes) in list.drain(..) {
                shared.send_to(&bytes, to);
            }
            return;
        }
        let Some(socket) = self.socket.as_ref() else {
            return;
        };
        for (to, bytes) in list.drain(..) {
            socket.send_to(&bytes, to).ok();
        }
    }

    /// Look for peers sharing an info hash (FR-17).
    pub fn find_peers(&mut self, info_hash: &NodeId) {
        if !self.config.enabled || !self.started {
            return;
        }
        self.client.begin_lookup(info_hash);
        if !self.lookups.iter().any(|(h, _)| h == info_hash) {
            self.lookups.push((*info_hash, 0));
        }
        self.pump();
    }

    /// Announce this client for an info hash, so others can find it (FR-17).
    pub fn announce(&mut self, info_hash: &NodeId, port: u16) {
        if !self.config.enabled || !self.started {
            return;
        }
        let outbox = self.take_outbox();
        let mut outbox = outbox;
        self.client.announce_peer(info_hash, port, &mut outbox);
        self.flush(&mut outbox);
    }

    /// Run one DHT step: read what has arrived, send what is queued, and let
    /// the client retire stale state.
    ///
    /// The engine calls this on its own tick. It never blocks for long: the
    /// socket reads are non-blocking and the client's work is bounded (NFR-13).
    pub fn pump(&mut self) {
        if !self.config.enabled || !self.started {
            return;
        }
        // Read whatever has arrived since the last tick. `try_recv` is
        // non-blocking, so this loop drains the socket without waiting.
        let mut buf = [0u8; underpass_dht::transport::DATAGRAM_BUFFER];
        // On the shared port the endpoint has already read and sorted what
        // arrived; the DHT's share waits there.
        let held = self.shared.as_ref().map(|s| s.take_held()).unwrap_or_default();
        for (from, data) in held {
            self.on_datagram(from, &data);
        }
        // A short read timeout means this never blocks the engine thread.
        while let Some(socket) = self.socket.as_ref() {
            let (n, from) = match socket.recv_from(&mut buf) {
                Ok(v) => v,
                // Windows reports an ICMP "port unreachable" for an earlier
                // datagram as WSAECONNRESET on the next read. It says nothing
                // about what is queued now, so the drain carries on; stopping
                // here left every reply behind it waiting for the next tick.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            };
            let data = buf[..n].to_vec();
            self.on_datagram(from, &data);
        }

        // Send anything the client queued, then its scheduled queries.
        let mut outbox = self.take_outbox();
        self.client.tick(&mut outbox);
        self.continue_lookups(&mut outbox);
        self.flush(&mut outbox);
    }

    /// Hand one datagram to the client and keep the peers it found.
    fn on_datagram(&mut self, from: SocketAddr, data: &[u8]) {
        let peers = self.client.on_datagram_for(from, data);
        if !peers.is_empty() {
            underpass_log::info!("DHT found {} peer(s)", peers.len());
        }
        for p in peers {
            // Bounded: the engine drains this every tick, so the cap only
            // matters if it stops doing so (NFR-8).
            if self.found.len() < MAX_UNCLAIMED && !self.found.contains(&p) {
                self.found.push(p);
            }
        }
    }

    /// Empty outbox helper.
    fn take_outbox(&self) -> Outbox {
        Outbox::default()
    }

    /// Issue the next round of peer lookups that are still running.
    fn continue_lookups(&mut self, outbox: &mut Outbox) {
        for (hash, round) in self.lookups.iter_mut() {
            if *round >= underpass_dht::client::MAX_LOOKUP_ROUNDS {
                continue;
            }
            // A round only counts when it went out: one still waiting on its
            // answers (or timeouts) is not a round spent. Counting every pump
            // burnt all eight rounds in two seconds, before any node answered.
            if self.client.get_peers(hash, outbox) {
                *round += 1;
            }
        }
        // A lookup that has run its rounds is finished.
        self.lookups
            .retain(|(_, round)| *round < underpass_dht::client::MAX_LOOKUP_ROUNDS);
    }

    /// Write the queued datagrams to the socket.
    fn flush(&mut self, outbox: &mut Outbox) {
        if outbox.to_send.is_empty() {
            return;
        }
        self.flush_list(std::mem::take(&mut outbox.to_send));
    }

    /// Drain the peers discovered since the last call, for the engine to
    /// connect to (FR-25).
    pub fn take_peers(&mut self) -> Vec<PeerAddr> {
        std::mem::take(&mut self.found)
            .into_iter()
            .map(|(_, peer)| peer)
            .collect()
    }

    /// Drain the peers discovered since the last call, each with the info
    /// hash it was found for, so it joins only that torrent (FR-25).
    pub fn take_peers_by_hash(&mut self) -> Vec<(NodeId, PeerAddr)> {
        std::mem::take(&mut self.found)
    }

    /// True while a lookup for `info_hash` is still running.
    pub fn is_looking_up(&self, info_hash: &NodeId) -> bool {
        self.lookups.iter().any(|(h, _)| h == info_hash)
    }

    /// True when the socket could not be bound, with the reason.
    pub fn socket_error(&self) -> Option<&str> {
        self.socket_error.as_deref()
    }

    /// Stop the DHT and release the socket.
    pub fn shutdown(&mut self) {
        self.socket = None;
        self.shared = None;
    }
}
