//! One listening socket for the whole client (FR-23, FR-41).
//!
//! A BitTorrent client is reachable on one port, not one port per torrent: the
//! peer's handshake names the torrent it wants (BEP 3), so the socket is bound
//! once and each accepted connection is routed to the session that serves that
//! info hash. Binding per torrent meant only the first torrent could listen
//! and every later one failed with "only one usage of each socket address is
//! normally permitted" (WSAEADDRINUSE).
//!
//! The peer's handshake is read *before* ours is sent, because the peer
//! initiates: it has already sent its handshake, and ours has to name the
//! torrent it asked for. That read happens on the network thread
//! ([`crate::net`]), so a peer that connects and then says nothing costs the
//! engine nothing; reading it here blocked every torrent for up to the
//! handshake timeout.

use crate::net::InboundOutcome;
use crate::session::Session;
use crate::transport::{PeerListener, TransportError};
use std::sync::mpsc;

/// The process's listening socket and the routing of what it accepts.
pub struct SessionListener {
    listener: Option<PeerListener>,
    done_tx: mpsc::Sender<InboundOutcome>,
    done_rx: mpsc::Receiver<InboundOutcome>,
    /// The encryption mode an inbound peer is held to comes from here.
    config: std::sync::Arc<crate::Config>,
}

impl SessionListener {
    /// Bind the client's listening port (FR-23).
    pub fn bind(port: u16) -> Result<Self, TransportError> {
        let listener = if underpass_net::stack().embedded() {None} else {Some(PeerListener::bind(port).map_err(TransportError::Io)?)};
        let (done_tx, done_rx) = mpsc::channel();
        Ok(Self {
            listener,
            done_tx,
            done_rx,
            config: crate::Config::shared(),
        })
    }

    /// Use the settings the host shares with every session.
    pub fn share(&mut self, config: std::sync::Arc<crate::Config>) {
        self.config = config;
    }

    /// Take inbound µTP connections on the listening port as well, through
    /// the UDP socket µTP shares with the DHT (FR-16). Returns whether it
    /// could; on the VPN stack, or with the port taken, it cannot.
    pub fn accept_utp(&self) -> bool {
        self.listener.is_some() && crate::udp::accept_on(self.port(), self.done_tx.clone(), self.config.clone())
    }

    /// The port actually bound, which matters when 0 was requested.
    pub fn port(&self) -> u16 {
        self.listener.as_ref().map(PeerListener::port).or_else(||underpass_net::stack().forwarded_port()).unwrap_or(0)
    }

    /// Accept everything the kernel has queued, and hand each peer whose
    /// handshake has arrived to the session whose torrent it named. Returns
    /// how many were routed.
    ///
    /// A peer asking for a torrent this client does not have is dropped: there
    /// is no session to put it in, and holding the socket open would let an
    /// unknown peer occupy a slot (NFR-26).
    pub fn pump(&self, sessions: &mut [&mut Session]) -> u32 {
        if let Some(stream)=underpass_net::stack().accept_virtual(){
            crate::net::read_virtual_handshake(stream, self.done_tx.clone(), self.config.encryption());
        }
        while let Some((stream, from)) = self.listener.as_ref().and_then(|l|l.try_accept().ok().flatten()) {
            // A blocked address, or one making attempts too fast, is closed
            // before any handshake work is spent on it (PLAN-safety.md S5).
            if !crate::guard::admit_attempt(from) {
                continue;
            }
            // Without the runtime the socket is simply dropped, which the
            // peer sees as a refusal.
            let _ = crate::net::spawn_inbound(stream, from, self.done_tx.clone(), self.config.encryption());
        }
        let mut routed = 0;
        while let Ok(done) = self.done_rx.try_recv() {
            if self.route(done, sessions) {
                routed += 1;
            }
        }
        routed
    }

    /// Deliver one handshaken socket to its torrent.
    fn route(&self, done: InboundOutcome, sessions: &mut [&mut Session]) -> bool {
        let Ok(handshake) = underpass_wire::parse_handshake(&done.handshake) else {
            return false;
        };
        if !sessions.iter().any(|s| s.serves(handshake.info_hash)) {
            return false;
        }
        // One address may hold only so many incoming connections across
        // every torrent (PLAN-safety.md S2).
        let ip = done.from.ip();
        if crate::guard::limited(ip) {
            let held: usize = sessions.iter().map(|s| s.inbound_from(ip)).sum();
            if held >= crate::guard::inbound_per_ip() as usize {
                return false;
            }
        }
        let Some(session) = sessions.iter_mut().find(|s| s.serves(handshake.info_hash)) else {
            return false;
        };
        session
            .admit_handshaken(done.transport, done.handshake, done.from.to_string())
            .is_ok()
    }
}
