//! A real µTP connection over a UDP socket (FR-16).
//!
//! The connection in [`utp_conn`] is transport-free: it produces datagrams and
//! consumes datagrams. This is the part that puts them on a socket, and it is
//! written so two µTP clients can be driven against each other over loopback
//! without either knowing about the other.
//!
//! As with the TCP transport, the socket is non-blocking and driven from the
//! engine tick, so a silent peer never stalls the loop (NFR-13). Reads use
//! `try_recv`, which is the only way a non-blocking UDP socket can be serviced.

use crate::utp_conn::{random_conn_id, ConnError, Connection, State, Stats};
use crate::utp::PacketType;
use std::net::SocketAddr;
use underpass_net::PacketSocket as UdpSocket;
use std::time::Instant;

/// The largest datagram read into. One µTP packet plus its header fits well
/// inside this, and a longer datagram is not something this protocol sends.
pub const MAX_DATAGRAM: usize = 2048;

/// A µTP connection on a real socket.
pub struct UtpSocket {
    socket: UdpSocket,
    conn: Connection,
}

impl UtpSocket {
    /// Dial `peer` over µTP, as the initiator (FR-16).
    ///
    /// The connection id is chosen here rather than taken from a caller, because
    /// BEP 29 has the initiator pick a random one and let a collision fail
    /// naturally, which is cheaper than probing for a free id.
    pub fn connect(peer: SocketAddr, local: SocketAddr, now: Instant) -> std::io::Result<Self> {
        let socket = bind(local)?;
        Ok(Self {
            socket,
            conn: Connection::connect(peer, random_conn_id(), now),
        })
    }

    pub fn state(&self) -> State {
        self.conn.state()
    }

    pub fn peer(&self) -> SocketAddr {
        self.conn.peer()
    }

    pub fn stats(&self) -> Stats {
        self.conn.stats()
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Write application bytes, which the transport splits into packets.
    pub fn write(&mut self, data: &[u8], now: Instant) -> Result<usize, ConnError> {
        self.conn.write(data, now)
    }

    /// Close the sending direction.
    pub fn close(&mut self, now: Instant) -> Result<(), ConnError> {
        self.conn.close(now)
    }

    /// Abort the connection.
    pub fn reset(&mut self, now: Instant) {
        self.conn.reset(now);
    }

    /// Run one step: send what is queued, read what has arrived, and return the
    /// bytes that became readable.
    ///
    /// Returns `(readable_bytes, readable_packets)`. The packet count matters
    /// because a µTP peer may hold a handshake back until the BitTorrent bytes
    /// inside it arrive, and the caller cannot tell an empty stream from a
    /// silent peer without it.
    pub fn poll(&mut self, now: Instant) -> std::io::Result<(Vec<u8>, usize)> {
        // Send first: the retransmit timers and the periodic ack are both
        // advanced by `poll`, so a read-heavy tick still keeps the peer alive.
        for datagram in self.conn.poll(now) {
            let _ = self.socket.send_to(&datagram, self.conn.peer());
        }

        let mut received = Vec::new();
        let mut packets = 0usize;
        let mut buf = [0u8; MAX_DATAGRAM];
        while let Some((n, _from)) = try_recv(&self.socket, &mut buf)? {
            packets += 1;
            // A datagram that is not a µTP packet, or that belongs to another
            // connection, is dropped rather than treated as an error: a shared
            // UDP port sees unrelated traffic, and the protocol is only one of
            // the things that can arrive on it.
            match self.conn.on_datagram(&buf[..n], now) {
                Ok(bytes) => received.extend_from_slice(&bytes),
                Err(ConnError::WrongConnection) => continue,
                // A payload a single packet could not carry is dropped too; the
                // peer's sequence numbers will recover the stream.
                Err(ConnError::PayloadTooLarge(_)) => continue,
                Err(ConnError::NotOpen) => break,
                Err(ConnError::SendBufferFull) => continue,
            }
        }
        Ok((received, packets))
    }

    /// The bytes that have become readable, without stepping the transport.
    pub fn take_received(&mut self, now: Instant) -> Vec<u8> {
        self.conn.take_received(now)
    }

    /// Whether the peer's FIN has arrived and the stream has drained.
    pub fn is_closed(&self) -> bool {
        self.conn.state() == State::Closed
    }
}

impl Drop for UtpSocket {
    fn drop(&mut self) {
        // A µTP connection is closed by a FIN, so a dropped one is reset: the
        // peer then stops retransmitting for a stream that will never be read.
        self.conn.reset(Instant::now());
    }
}

/// A listening socket that answers µTP SYNs.
///
/// FR-16 puts inbound µTP out of the 1.0 scope, so the running client does not
/// listen for it. This exists so the transport can be tested against a second
/// implementation of the same code, which is the only way to catch the two
/// sides disagreeing about the handshake.
pub struct UtpListener {
    socket: UdpSocket,
}

impl UtpListener {
    pub fn bind(local: SocketAddr) -> std::io::Result<Self> {
        Ok(Self {
            socket: bind(local)?,
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Accept one incoming connection if a SYN is waiting.
    ///
    /// The SYN names the connection id the initiator wants to receive on, which
    /// is what the responder replies with (BEP 29), so it has to be read from the
    /// datagram rather than chosen here.
    pub fn try_accept(&self, now: Instant) -> std::io::Result<Option<UtpSocket>> {
        let mut buf = [0u8; MAX_DATAGRAM];
        let (n, from) = match try_recv(&self.socket, &mut buf)? {
            Some(v) => v,
            // Nothing more queued, which is the normal end of the drain.
            None => return Ok(None),
        };
        let Ok(header) = crate::utp::decode(&buf[..n]) else {
            // Not a µTP packet: a shared UDP port sees other traffic, and it is
            // not this listener's business.
            return Ok(None);
        };
        if header.packet_type != PacketType::Syn {
            // The initiator sends the SYN first, so anything else here belongs
            // to a connection this listener has already accepted.
            return Ok(None);
        }
        let conn = Connection::accept(from, header.connection_id, header.seq_nr, now);
        // The responder answers from the socket that received the SYN, because
        // the peer dialled this address and expects the replies from it. A
        // clone shares the socket, so the source address is the one it dialled.
        Ok(Some(UtpSocket {
            socket: self.socket.try_clone()?,
            conn,
        }))
    }
}

/// Receive one datagram without blocking. `Ok(None)` means nothing is queued.
///
/// `UdpSocket::try_recv` is still unstable, so a zero-length read timeout plus a
/// zero byte count is how a non-blocking drain is expressed on stable Rust: the
/// socket is non-blocking, so `recv_from` returns `WouldBlock` immediately when
/// the queue is empty and never waits for a peer.
fn try_recv(socket: &UdpSocket, buf: &mut [u8]) -> std::io::Result<Option<(usize, SocketAddr)>> {
    match socket.recv_from(buf) {
        Ok(v) => Ok(Some(v)),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Bind a non-blocking UDP socket for one µTP connection.
fn bind(local: SocketAddr) -> std::io::Result<UdpSocket> {
    let socket = underpass_net::stack().packets(local)?;
    // Non-blocking is what lets the engine tick service every connection without
    // awaiting any of them (NFR-13).
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// True when `datagram` is a µTP packet at all, used to tell µTP traffic from
/// anything else sharing the port.
pub fn looks_like_utp(datagram: &[u8]) -> bool {
    crate::utp::decode(datagram).is_ok()
}

/// The packet type of a datagram, for tests and diagnostics.
pub fn packet_kind(datagram: &[u8]) -> Option<PacketType> {
    crate::utp::decode(datagram).ok().map(|h| h.packet_type)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn clock() -> Instant {
        Instant::now()
    }

    /// Drive a client and a responder until `done` or the deadline, advancing
    /// both on every pass.
    fn pump_pair(
        client: &mut UtpSocket,
        server: &mut UtpSocket,
        mut done: impl FnMut(&mut UtpSocket, &mut UtpSocket) -> bool,
    ) -> bool {
        // The deadline is counted in passes rather than compared against the
        // clock, so a slow or failing step cannot extend the loop: every pass
        // sleeps, so a pass count is a lower bound on elapsed time.
        let deadline = clock() + Duration::from_secs(5);
        let mut passes = 0usize;
        while clock() < deadline && passes < 2_000 {
            passes += 1;
            client.poll(clock()).expect("the client polls");
            server.poll(clock()).expect("the responder polls");
            if done(client, server) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    /// A connected client and responder pair over loopback.
    fn connected_pair() -> (UtpSocket, UtpSocket) {
        let listener =
            UtpListener::bind("127.0.0.1:0".parse().unwrap()).expect("the listener binds");
        let server_addr = listener.local_addr().unwrap();
        let mut client =
            UtpSocket::connect(server_addr, "127.0.0.1:0".parse().unwrap(), clock())
                .expect("the client binds");

        let mut server = None;
        let deadline = clock() + Duration::from_secs(5);
        let mut passes = 0usize;
        while clock() < deadline && server.is_none() && passes < 2_000 {
            passes += 1;
            if let Some(conn) = listener.try_accept(clock()).expect("accept works") {
                server = Some(conn);
            }
            // The client sends its SYN on the first poll, and the responder
            // answers on the next, so both sides are polled on every pass.
            client.poll(clock()).expect("the client polls");
            if let Some(s) = server.as_mut() {
                s.poll(clock()).expect("the responder polls");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        (client, server.expect("the SYN arrived"))
    }

    #[test]
    fn two_clients_complete_the_handshake() {
        // The end-to-end path FR-16 asks for: a µTP SYN answered by a bare
        // state packet, over real datagrams.
        let (mut client, mut server) = connected_pair();
        assert!(
            pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected),
            "the client connected"
        );
    }

    #[test]
    fn data_flows_over_a_real_socket() {
        let (mut client, mut server) = connected_pair();
        pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected);
        let payload = b"the bit torrent handshake bytes";
        let wrote = client.write(payload, clock()).expect("the write is accepted");
        assert_eq!(wrote, payload.len(), "the whole payload was queued");

        let mut received = Vec::new();
        let deadline = clock() + Duration::from_secs(5);
        let mut passes = 0usize;
        while received.len() < payload.len() && clock() < deadline && passes < 2_000 {
            passes += 1;
            client.poll(clock()).expect("the client polls");
            // The bytes arrive as part of the poll that read them, so they come
            // from its return value rather than from a later drain.
            let (read, _) = server.poll(clock()).expect("the responder polls");
            received.extend(read);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(received, payload, "in order, unchanged");
    }

    #[test]
    fn the_responder_can_send_back() {
        let (mut client, mut server) = connected_pair();
        pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected);
        let sent = server.write(b"and a reply", clock());
        assert_eq!(sent, Ok(11), "the responder may send once connected");
        let mut received = Vec::new();
        let deadline = clock() + Duration::from_secs(5);
        let mut passes = 0usize;
        while received.len() < 11 && clock() < deadline && passes < 2_000 {
            passes += 1;
            server.poll(clock()).expect("the responder polls");
            let (read, _) = client.poll(clock()).expect("the client polls");
            received.extend(read);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(&received[..11], b"and a reply");
    }

    #[test]
    fn a_large_payload_is_split_into_packets_and_reassembled() {
        // µTP sequence numbers count packets, so a payload larger than one packet
        // is the case that exercises the reassembly path.
        let (mut client, mut server) = connected_pair();
        pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected);

        let payload: Vec<u8> = (0..4000u32).map(|i| (i % 251) as u8).collect();
        let mut offset = 0usize;
        let mut received = Vec::new();
        // The window is only a few packets wide, so the writer has to be pumped
        // repeatedly as acks open it up. The deadline is computed once: a
        // condition that re-reads the clock would never expire.
        let deadline = clock() + Duration::from_secs(10);
        let mut passes = 0usize;
        while received.len() < payload.len()
            && clock() < deadline
            && passes < 5_000
        {
            passes += 1;
            if offset < payload.len() {
                offset += client.write(&payload[offset..], clock()).unwrap_or(0);
            }
            client.poll(clock()).expect("the client polls");
            // The bytes arrive as part of the poll that read them, so they come
            // from its return value rather than from a later drain.
            let (read, _) = server.poll(clock()).expect("the responder polls");
            received.extend(read);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(received.len(), payload.len(), "every byte arrived");
        assert_eq!(received, payload, "and in order");
    }

    #[test]
    fn a_fin_closes_the_connection_from_both_sides() {
        let (mut client, mut server) = connected_pair();
        pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected);
        client.write(b"bye", clock()).unwrap();
        client.close(clock()).expect("the close is accepted");
        // A connection is closed only once both directions have finished, so the
        // responder sends its own FIN after it has seen the client's.
        let deadline = clock() + Duration::from_secs(5);
        let mut passes = 0usize;
        let mut responder_closed = false;
        while clock() < deadline && passes < 2_000 {
            passes += 1;
            client.poll(clock()).expect("the client polls");
            server.poll(clock()).expect("the responder polls");
            if !responder_closed && server.connection().peer_fin_seen() {
                server.close(clock()).expect("the responder closes too");
                responder_closed = true;
            }
            if server.is_closed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            responder_closed,
            "the responder saw the client's FIN"
        );
        assert!(server.is_closed(), "and both directions finished");
    }

    #[test]
    fn a_reset_ends_the_connection() {
        let (mut client, mut server) = connected_pair();
        pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected);
        client.reset(clock());
        let deadline = clock() + Duration::from_secs(5);
        let mut passes = 0usize;
        while server.state() != State::Reset && clock() < deadline && passes < 2_000 {
            passes += 1;
            client.poll(clock()).expect("the client polls");
            server.poll(clock()).expect("the responder polls");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(server.state(), State::Reset, "the responder saw the reset");
    }

    #[test]
    fn stats_count_the_bytes_that_passed() {
        let (mut client, mut server) = connected_pair();
        pump_pair(&mut client, &mut server, |c, _s| c.state() == State::Connected);
        client.write(b"12345", clock()).unwrap();
        let stats = client.stats();
        assert!(stats.packets_sent >= 2, "the SYN and the data");
        assert!(stats.bytes_sent >= 5, "the payload is counted");
    }

    #[test]
    fn a_datagram_is_recognised_as_utp() {
        let mut c = Connection::connect("127.0.0.1:1".parse().unwrap(), 0x1000, clock());
        let out = c.poll(clock());
        assert_eq!(out.len(), 1);
        assert!(looks_like_utp(&out[0]), "our own SYN is a µTP packet");
        assert_eq!(packet_kind(&out[0]), Some(PacketType::Syn));
        // A BitTorrent handshake is not a µTP packet, so a shared UDP port can
        // tell the two apart.
        assert!(!looks_like_utp(b"d8:announce20:http://tracker/"));
        assert!(!looks_like_utp(&[]));
    }

    #[test]
    fn the_listener_ignores_a_non_utp_datagram() {
        // A shared UDP port carries other traffic, and it is not this listener's
        // business.
        let listener =
            UtpListener::bind("127.0.0.1:0".parse().unwrap()).expect("the listener binds");
        let addr = listener.local_addr().unwrap();
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("the sender binds");
        sender
            .send_to(b"d8:announce20:http://tracker/", addr)
            .expect("the datagram goes out");
        std::thread::sleep(Duration::from_millis(20));
        assert!(listener.try_accept(clock()).unwrap().is_none());
    }
}
