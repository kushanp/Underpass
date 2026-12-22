//! The TCP transport for peer connections (FR-16, FR-15).
//!
//! Since A3 the session drives a connection through a
//! [`PeerLink`](crate::PeerLink) on the network runtime. This synchronous
//! transport remains for the paths that handshake on the calling thread
//! (a session's own listener, `connect_outbound`, and the tests), which
//! then hand the socket over with [`TcpTransport::into_link`].
//!
//! The socket is a plain non-blocking `std::net::TcpStream` rather than a
//! Tokio one. The engine tick is synchronous — it must never await a silent
//! peer — so reads return `Ok(None)` when nothing is queued, and writes go out
//! without a reactor. Keeping it blocking-capable only for the handshake means
//! the connect path stays simple.
//!
//! Framing is the 4-byte big-endian length prefix from `underpass-wire`, with a hard
//! cap checked before any body is read, so a hostile peer cannot force a large
//! allocation (NFR-32, AC-22).

use underpass_budget::{Budget, Pool, Reservation};
use underpass_peer::Disconnect;
use underpass_wire::{decode_body, encode_framed, Message, MAX_MESSAGE_BYTES};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// How long to wait for the handshake, the one blocking operation per
/// connection. The engine thread is the one waiting, so a peer that connects
/// and then says nothing costs at most this much of a tick (FR-26, NFR-20).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a write may block. Only the handshake path writes in blocking
/// style; framed messages go through the send buffer.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most unsent bytes a connection may hold. A peer that stops reading
/// while we keep queuing blocks for it is dropped at this point rather than
/// allowed to grow the process (NFR-7, NFR-26). Sixteen 16 KiB blocks plus
/// framing fit comfortably.
pub const MAX_SEND_BUFFER: usize = 1024 * 1024;
/// How much is read from the socket at a time, straight into the receive
/// buffer.
const READ_CHUNK: usize = 16 * 1024;
/// What a connection reserves from the peer buffer pool when it opens, and
/// keeps: enough to receive a 16 KiB block and queue a few requests
/// (NFR-6, NFR-7). The pool's 64 MiB default covers 2 048 connections at
/// this size, the connection pool's own ceiling.
pub const CONNECTION_BUFFER_BASELINE: usize = 32 * 1024;
/// The receive buffer capacity kept between reads; more is given back once
/// a large message has been consumed (NFR-5).
const RX_KEEP: usize = 32 * 1024;
/// The send buffer capacity kept once everything has gone out (NFR-5).
const TX_KEEP: usize = 8 * 1024;

/// `PartialEq` compares the variants, ignoring the `io::Error` payload, so
/// callers can match on "the peer closed" without matching on an error value.
impl PartialEq for TransportError {
    fn eq(&self, other: &Self) -> bool {
        use TransportError::*;
        match (self, other) {
            (Closed, Closed) | (Timeout, Timeout) | (Protocol, Protocol) => true,
            (Oversized(a), Oversized(b)) => a == b,
            (Io(_), Io(_)) => true,
            _ => false,
        }
    }
}

impl Eq for TransportError {}

#[derive(Debug)]
pub enum TransportError {
    /// The peer closed the connection.
    Closed,
    /// The peer said nothing for longer than the idle limit.
    Timeout,
    /// A protocol rule was broken.
    Protocol,
    /// A message exceeded the size cap.
    Oversized(u32),
    /// The message could not be decoded.
    Wire(underpass_wire::WireError),
    Io(std::io::Error),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::Closed => write!(f, "the peer closed the connection"),
            TransportError::Timeout => write!(f, "the peer timed out"),
            TransportError::Protocol => write!(f, "protocol violation"),
            TransportError::Oversized(n) => write!(f, "oversized message: {n} bytes"),
            TransportError::Wire(e) => write!(f, "wire error: {e}"),
            TransportError::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<std::io::Error> for TransportError {
    fn from(e: std::io::Error) -> Self {
        TransportError::Io(e)
    }
}

/// A framed peer connection.
pub struct TcpTransport {
    /// `None` once handed to a link.
    stream: Option<underpass_net::Connection>,
    peer: Option<SocketAddr>,
    /// Bytes read past the last complete message, awaiting the rest (NFR-32).
    rx: Vec<u8>,
    /// Framed bytes accepted for sending that the socket has not taken yet.
    tx: Vec<u8>,
    /// How much of `tx` has already been written.
    tx_sent: usize,
    /// The peer buffer pool reservation covering `rx` and `tx`, once
    /// [`meter`](Self::meter) is called. It tracks their capacity, so the
    /// budget sees what the buffers really hold (NFR-7).
    meter: Option<Reservation>,
    /// The stream ciphers, when the peer agreed to protocol encryption.
    /// Bytes are encrypted as they enter `tx` and decrypted as they enter
    /// `rx`, so each byte passes its cipher exactly once however the socket
    /// splits the reads and writes.
    cipher: Option<Box<underpass_wire::mse::Cipher>>,
}

impl TcpTransport {
    /// Wrap a freshly connected socket.
    ///
    /// The caller sends and reads the handshake, because both sides need the
    /// other's bytes: the initiator sends first, the acceptor reads first. The
    /// socket stays blocking with a read timeout until `read_handshake`
    /// completes, then goes non-blocking for the tick.
    pub fn from_established(stream: impl Into<underpass_net::Connection>) -> Self {
        let mut stream=stream.into();
        stream.set_nodelay(true).ok();
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
        stream.set_read_timeout(None).ok();
        stream.set_nonblocking(true).ok();
        let peer = stream.peer_addr().ok();
        Self {
            stream: Some(stream),
            peer,
            rx: Vec::new(),
            tx: Vec::new(),
            tx_sent: 0,
            meter: None,
            cipher: None,
        }
    }

    /// Carry on a connection whose encrypted handshake has just finished:
    /// `cipher` covers everything from here on, and `received` is what the
    /// handshake read past the peer's own, already decrypted.
    pub fn secure(&mut self, cipher: Option<Box<underpass_wire::mse::Cipher>>, received: &[u8]) {
        self.cipher = cipher;
        self.rx.extend_from_slice(received);
    }

    /// True when this connection's traffic is encrypted.
    pub fn is_encrypted(&self) -> bool {
        self.cipher.is_some()
    }

    /// Count this connection's buffers against `budget`'s peer buffer pool
    /// from now on (NFR-7).
    ///
    /// [`CONNECTION_BUFFER_BASELINE`] is reserved up front, and returns
    /// false, leaving the transport unmetered, when the pool cannot cover
    /// it: the caller refuses the connection rather than exceed the budget.
    pub fn meter(&mut self, budget: &'static Budget) -> bool {
        let want = self.buffer_capacity().max(CONNECTION_BUFFER_BASELINE);
        match budget.try_reserve(Pool::PeerBuffers, want) {
            Some(r) => {
                self.meter = Some(r);
                true
            }
            None => false,
        }
    }

    /// Bytes the send and receive buffers hold allocated.
    pub fn buffer_capacity(&self) -> usize {
        self.rx.capacity() + self.tx.capacity()
    }

    /// Bytes reserved for this connection's buffers, 0 when unmetered.
    pub fn reserved_bytes(&self) -> usize {
        self.meter.as_ref().map_or(0, Reservation::bytes)
    }

    /// Resize the reservation to cover `bytes` of buffer, never less than
    /// the baseline. False when the pool refuses the growth.
    fn cover(&mut self, bytes: usize) -> bool {
        match self.meter.as_mut() {
            Some(m) => m.try_resize(bytes.max(CONNECTION_BUFFER_BASELINE)),
            None => true,
        }
    }

    /// Bring the reservation in line with the buffers after they changed.
    /// Growth here is already allocated, so a refusal leaves the reservation
    /// short until the buffers shrink; every path that grows a buffer asks
    /// first, so that only happens by a rounding margin.
    fn sync_meter(&mut self) {
        let held = self.buffer_capacity();
        let _ = self.cover(held);
    }

    /// Make room in the send buffer for `bytes` more, if the peer buffer
    /// pool allows it (NFR-7). False means wait: the message stays queued
    /// and goes out once the buffer has drained.
    pub fn reserve_room(&mut self, bytes: usize) -> bool {
        let free = self.tx.capacity() - self.tx.len();
        if free >= bytes {
            return true;
        }
        if self.tx_sent > 0 {
            // Reclaim the written prefix before asking for more.
            self.tx.drain(..self.tx_sent);
            self.tx_sent = 0;
            if self.tx.capacity() - self.tx.len() >= bytes {
                return true;
            }
        }
        let want_tx = self.tx.len() + bytes;
        if !self.cover(self.rx.capacity() + want_tx) {
            return false;
        }
        self.tx.reserve_exact(want_tx - self.tx.len());
        self.sync_meter();
        true
    }

    /// Make room to read [`READ_CHUNK`] more bytes. False when the pool
    /// refuses: the peer's bytes then wait in the kernel, which slows it
    /// down instead of growing the process (NFR-7).
    fn room_to_read(&mut self) -> bool {
        if self.rx.capacity() - self.rx.len() >= READ_CHUNK {
            return true;
        }
        let want_rx = (self.rx.len() + READ_CHUNK).next_power_of_two();
        if !self.cover(want_rx + self.tx.capacity()) {
            return false;
        }
        self.rx.reserve_exact(want_rx - self.rx.len());
        self.sync_meter();
        true
    }

    /// Hand the socket, the cipher and anything already read past the
    /// handshake to a [`PeerLink`](crate::PeerLink) on the network runtime,
    /// which drives the connection from here on (PLAN-architecture.md A3).
    pub fn into_link(mut self) -> Result<crate::PeerLink, TransportError> {
        let unavailable = || {
            TransportError::Io(std::io::Error::other("the network runtime is unavailable"))
        };
        let rt = crate::net::handle().ok_or_else(unavailable)?;
        let peer = self
            .peer
            .ok_or_else(|| TransportError::Io(std::io::Error::other("no peer address")))?;
        let cipher = self.cipher.take();
        let received = std::mem::take(&mut self.rx);
        let stream = self.stream.take().ok_or(TransportError::Closed)?;
        let io = match stream.into_inner() {
            Ok(native) => {
                native.set_nonblocking(true)?;
                let _entered = rt.enter();
                crate::mse::Io::Tcp(tokio::net::TcpStream::from_std(native)?)
            }
            Err(tunnel) => crate::mse::Io::Virtual(tunnel),
        };
        Ok(crate::PeerLink::start(io, cipher, received, peer, rt))
    }

    fn stream(&mut self) -> Result<&mut underpass_net::Connection, TransportError> {
        self.stream.as_mut().ok_or(TransportError::Closed)
    }

    /// Give back buffer space a burst left behind (NFR-5).
    fn relax(&mut self) {
        let mut changed = false;
        if self.rx.capacity() > RX_KEEP && self.rx.len() <= RX_KEEP / 2 {
            self.rx.shrink_to(RX_KEEP);
            changed = true;
        }
        if self.tx.capacity() > TX_KEEP && self.tx.len() == self.tx_sent {
            self.tx.clear();
            self.tx_sent = 0;
            self.tx.shrink_to(TX_KEEP);
            changed = true;
        }
        if changed {
            self.sync_meter();
        }
    }

    /// Wrap an accepted socket.
    pub fn from_accepted(stream: TcpStream) -> Self {
        Self::from_established(stream)
    }

    /// Send our handshake bytes.
    pub fn send_handshake(&mut self, hs: &[u8]) -> Result<(), TransportError> {
        let mut hs = hs.to_vec();
        if let Some(cipher) = self.cipher.as_mut() {
            cipher.enc.apply(&mut hs);
        }
        let stream = self.stream()?;
        stream.write_all(&hs).map_err(TransportError::Io)?;
        stream.flush().map_err(TransportError::Io)
    }

    /// Read the peer's BEP 3 handshake: exactly its 68 bytes, and no more.
    ///
    /// The socket must already be non-blocking: a peer that never replies must
    /// not stall the engine thread for the connect timeout. `WouldBlock`
    /// becomes [`TransportError::Timeout`] once the handshake deadline passes,
    /// and the session records the peer as unreachable and moves on (FR-26).
    ///
    /// Anything the peer sent after the handshake stays in the receive buffer.
    /// The BEP 10 extension handshake is a message (id 20), not a tail on the
    /// handshake, so consuming extra bytes here misaligned every message that
    /// followed: a real peer's opening exchange was eaten as "extensions" and
    /// the connection died on a garbage length prefix (FR-15).
    pub fn read_handshake(&mut self) -> Result<Vec<u8>, TransportError> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        // One byte wider than the handshake, so a peer that sends its opening
        // exchange in the same segment leaves a visible remainder.
        let mut buf = vec![0u8; underpass_wire::HANDSHAKE_LEN + 1];
        let mut got = 0;
        while got < underpass_wire::HANDSHAKE_LEN {
            match self.stream()?.read(&mut buf[got..]) {
                Ok(0) => return Err(TransportError::Closed),
                Ok(n) => {
                    if let Some(cipher) = self.cipher.as_mut() {
                        cipher.dec.apply(&mut buf[got..got + n]);
                    }
                    got += n;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(TransportError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
        // Anything past the handshake is a real message and belongs in the
        // receive buffer, not in the handshake (FR-15).
        self.rx.extend_from_slice(&buf[underpass_wire::HANDSHAKE_LEN..got]);
        buf.truncate(underpass_wire::HANDSHAKE_LEN);
        Ok(buf)
    }

    /// Read one framed message without blocking.
    ///
    /// `Ok(None)` means the buffered bytes are an incomplete message, or that
    /// nothing at all is queued, so the tick can service every peer without
    /// awaiting any of them.
    pub fn try_read_message(&mut self) -> Result<Option<Message>, TransportError> {
        // Anything already buffered is served first: a peer typically sends its
        // whole opening exchange in one segment, and returning early would
        // strand the rest with no one to trigger another read.
        if let Some(msg) = self.decode_buffered()? {
            return Ok(Some(msg));
        }
        if !self.room_to_read() {
            return Ok(None);
        }
        // Read straight into the buffer's spare room rather than through a
        // stack copy.
        let start = self.rx.len();
        self.rx.resize(start + READ_CHUNK, 0);
        let Some(stream) = self.stream.as_mut() else {
            self.rx.truncate(start);
            return Err(TransportError::Closed);
        };
        let read = stream.read(&mut self.rx[start..]);
        match read {
            Ok(0) => {
                self.rx.truncate(start);
                Err(TransportError::Closed)
            }
            Ok(n) => {
                self.rx.truncate(start + n);
                if let Some(cipher) = self.cipher.as_mut() {
                    cipher.dec.apply(&mut self.rx[start..]);
                }
                self.decode_buffered()
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                self.rx.truncate(start);
                self.relax();
                Ok(None)
            }
            Err(e) => {
                self.rx.truncate(start);
                Err(TransportError::Io(e))
            }
        }
    }

    /// Take one complete message from the receive buffer, if there is one.
    fn decode_buffered(&mut self) -> Result<Option<Message>, TransportError> {
        // A keep-alive is a bare zero length.
        if self.rx.len() >= 4 && self.rx[..4] == [0, 0, 0, 0] {
            self.rx.drain(..4);
            return Ok(Some(Message::KeepAlive));
        }
        if self.rx.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.rx[0], self.rx[1], self.rx[2], self.rx[3]]);
        if len > MAX_MESSAGE_BYTES {
            // NFR-32: refuse before allocating the peer's claimed size.
            self.rx.clear();
            return Err(TransportError::Oversized(len));
        }
        if self.rx.len() < 4 + len as usize {
            return Ok(None); // the rest has not arrived
        }
        let body = self.rx[4..4 + len as usize].to_vec();
        self.rx.drain(..4 + len as usize);
        let msg = decode_body(&body).map_err(TransportError::Wire)?;
        Ok(Some(msg))
    }

    /// Queue one framed message and write as much as the socket takes now.
    ///
    /// The socket is non-blocking, so a write can be partial. What it does not
    /// take stays in the send buffer and goes out on a later
    /// [`flush_pending`](Self::flush_pending), in order. The previous version
    /// retried the *whole* frame after a partial `write_all`, which sent its
    /// first bytes twice and desynchronised the stream; and its write timeout
    /// does nothing on a non-blocking socket, so the retry failed anyway and
    /// the peer was dropped (FR-15).
    pub fn send_message(&mut self, msg: &Message) -> Result<(), TransportError> {
        if self.try_send_message(msg)? {
            Ok(())
        } else {
            Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "the peer buffer budget is exhausted",
            )))
        }
    }

    /// Like [`send_message`](Self::send_message), but `Ok(false)` when the
    /// peer buffer pool cannot hold the message yet: nothing was queued, and
    /// the caller keeps it for a later try (NFR-7).
    pub fn try_send_message(&mut self, msg: &Message) -> Result<bool, TransportError> {
        let bytes = encode_framed(msg).map_err(TransportError::Wire)?;
        if self.pending_len() + bytes.len() > MAX_SEND_BUFFER {
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "the peer is not reading; send buffer full",
            )));
        }
        if !self.reserve_room(bytes.len()) {
            return Ok(false);
        }
        let queued = self.tx.len();
        self.tx.extend_from_slice(&bytes);
        if let Some(cipher) = self.cipher.as_mut() {
            cipher.enc.apply(&mut self.tx[queued..]);
        }
        self.flush_pending()?;
        Ok(true)
    }

    /// Write queued bytes until the socket would block. `Ok` whether or not
    /// everything went; an error means the connection is gone.
    pub fn flush_pending(&mut self) -> Result<(), TransportError> {
        while self.tx_sent < self.tx.len() {
            let Some(stream) = self.stream.as_mut() else {
                return Err(TransportError::Closed);
            };
            match stream.write(&self.tx[self.tx_sent..]) {
                Ok(0) => return Err(TransportError::Closed),
                Ok(n) => self.tx_sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
        if self.tx_sent == self.tx.len() {
            self.tx.clear();
            self.tx_sent = 0;
        } else if self.tx_sent >= 64 * 1024 {
            // Reclaim the written prefix once it is worth the copy, so the
            // buffer does not creep forward forever.
            self.tx.drain(..self.tx_sent);
            self.tx_sent = 0;
        }
        Ok(())
    }

    /// Bytes accepted for sending but not yet written.
    pub fn pending_len(&self) -> usize {
        self.tx.len() - self.tx_sent
    }

    /// The remote address, which is the peer's identity for logging and for
    /// routing block messages back to the right connection.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// Close the socket.
    pub fn close(&mut self) {
        if let Some(stream) = &self.stream {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for TcpTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// A listening socket for inbound peer connections (FR-15, FR-23).
pub struct PeerListener {
    listener: TcpListener,
}

impl PeerListener {
    /// Bind to `port` on all interfaces.
    pub fn bind(port: u16) -> std::io::Result<Self> {
        let listener = underpass_net::stack().tcp_listen((std::net::Ipv4Addr::UNSPECIFIED, port).into())?;
        // `accept` is called once per tick, so it must not block the loop: a
        // blocking listener would park the engine thread until a peer arrives.
        listener.set_nonblocking(true)?;
        Ok(Self { listener })
    }

    /// The port actually bound, which matters when 0 was requested.
    pub fn port(&self) -> u16 {
        self.listener.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// Accept one connection without blocking. `Ok(None)` means none is ready.
    pub fn try_accept(&self) -> std::io::Result<Option<(TcpStream, SocketAddr)>> {
        match self.listener.accept() {
            Ok((stream, addr)) => {
                // The handshake completes on the session thread, so the accept
                // path itself never blocks the loop.
                stream.set_nonblocking(false)?;
                Ok(Some((stream, addr)))
            }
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
}

impl TransportError {
    /// The disconnect reason to record (FR-14).
    pub fn disconnect(&self) -> Disconnect {
        match self {
            TransportError::Closed => Disconnect::Remote,
            TransportError::Timeout => Disconnect::Timeout,
            TransportError::Protocol | TransportError::Oversized(_) | TransportError::Wire(_) => {
                Disconnect::Protocol
            }
            TransportError::Io(_) => Disconnect::Io,
        }
    }
}
