//! A peer connection driven by the network runtime (PLAN-architecture.md A3).
//!
//! Two tasks on the net runtime own the socket. The reader reads, decrypts,
//! splits frames and decodes messages, and queues them for the session; the
//! writer encrypts and writes what the session queued. The engine thread
//! never touches the socket: it takes messages from the queue and hands
//! framed bytes to the writer, and both tasks wake it when there is
//! something to do, so a block that arrives is acted on at once instead of
//! at the next 250 ms pass.
//!
//! Memory stays bounded the way it was (NFR-7). The reader holds at most
//! its credit in bytes it has read and the session has not taken: it starts
//! at [`INITIAL_CREDIT`], grows while the reader keeps running
//! into it, and is covered by the connection's peer-buffer reservation, so a
//! busy engine slows the socket and not the heap. The writer's queue is
//! capped at [`send_cap`], 1 MiB by default, beyond which the peer is not
//! reading and is dropped, as before.

use crate::mse::Io;
use crate::transport::{TransportError, CONNECTION_BUFFER_BASELINE, MAX_SEND_BUFFER};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use underpass_budget::{Budget, Pool, Reservation};
use underpass_wire::mse::{Cipher, Rc4};
use underpass_wire::{decode_body, encode_framed, Message, MAX_MESSAGE_BYTES};

/// The most the reader reads at a time.
const READ_CHUNK: usize = 64 * 1024;
/// The credit a connection starts with: one 16 KiB block and its framing.
/// The rest of [`CONNECTION_BUFFER_BASELINE`] is room to queue messages, so
/// an idle connection's reservation is the baseline, as before A3.
pub const INITIAL_CREDIT: usize = 20 * 1024;
/// The largest credit: one message at the size cap, plus a read. Today's
/// receive buffer grew to the same bound.
const MAX_CREDIT: usize = MAX_MESSAGE_BYTES as usize + 4 + READ_CHUNK;
/// What one connection may queue for sending before the session stops
/// handing it upload blocks ([`underpass_core::tuning::SEND_BUFFER`]).
static SEND_BUFFER: AtomicUsize = AtomicUsize::new(underpass_core::tuning::SEND_BUFFER.default as usize);

/// Set the send buffer per connection, in bytes, held to its bounds. Every
/// connection follows it from its next write.
pub fn set_send_buffer(bytes: u64) {
    let bytes = underpass_core::tuning::SEND_BUFFER.clamp(bytes);
    SEND_BUFFER.store(usize::try_from(bytes).unwrap_or(usize::MAX), Ordering::Relaxed);
}

/// The send buffer per connection, in bytes.
pub fn send_buffer() -> usize {
    SEND_BUFFER.load(Ordering::Relaxed)
}

/// When the queued bytes fall below this, half the send buffer, the writer
/// wakes the engine so it can hand over the next upload blocks.
pub(crate) fn send_low_water() -> usize {
    send_buffer() / 2
}

/// The most a connection may queue before its peer counts as not reading:
/// four times the send buffer, and never below [`MAX_SEND_BUFFER`].
pub fn send_cap() -> usize {
    (4 * send_buffer()).max(MAX_SEND_BUFFER)
}
/// How long a credit is kept above the baseline after the reader last ran
/// into it, before it is given back (NFR-5).
const CREDIT_IDLE: Duration = Duration::from_secs(2);
/// The capacity the writer keeps between bursts (NFR-5).
const TX_KEEP: usize = 16 * 1024;
/// How often a tunnel stream with nothing ready is looked at again.
const VIRTUAL_POLL: Duration = Duration::from_millis(2);

/// Why the reader stopped, kept until the session takes it.
enum End {
    Closed,
    Oversized(u32),
    Wire(underpass_wire::WireError),
    Io(std::io::Error),
}

impl End {
    fn into_error(self) -> TransportError {
        match self {
            End::Closed => TransportError::Closed,
            End::Oversized(n) => TransportError::Oversized(n),
            End::Wire(e) => TransportError::Wire(e),
            End::Io(e) => TransportError::Io(e),
        }
    }
}

#[derive(Default)]
struct Inbound {
    /// Decoded messages with the bytes each took on the wire.
    messages: VecDeque<(Message, usize)>,
    end: Option<End>,
}

struct Shared {
    inbound: Mutex<Inbound>,
    /// Bytes read and not yet taken by the session: queued messages plus a
    /// partial frame in the reader.
    held: AtomicUsize,
    /// What `held` may reach before the reader waits.
    credit: AtomicUsize,
    /// Times the reader waited for credit, so the session can grow it.
    starved: AtomicU32,
    /// The session took messages, or grew the credit.
    credit_back: Notify,
    /// Framed bytes for the writer, not yet encrypted.
    outbound: Mutex<Vec<u8>>,
    /// Bytes handed to the writer and not yet written.
    queued: AtomicUsize,
    outbound_ready: Notify,
    write_failed: Mutex<Option<std::io::Error>>,
    closed: AtomicBool,
}

impl Shared {
    fn lock_inbound(&self) -> std::sync::MutexGuard<'_, Inbound> {
        self.inbound.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn lock_outbound(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.outbound.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn end(&self, why: End) {
        self.lock_inbound().end.get_or_insert(why);
        crate::net::wake();
    }
}

/// The socket half the reader owns.
enum ReadSide {
    Tcp(tokio::net::tcp::OwnedReadHalf),
    Virtual(Arc<dyn underpass_net::virtual_io::Stream>),
    Utp(Arc<crate::udp::UtpStream>),
}

impl ReadSide {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ReadSide::Tcp(s) => s.read(buf).await,
            ReadSide::Utp(s) => s.read(buf).await,
            ReadSide::Virtual(s) => loop {
                match s.read(buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        tokio::time::sleep(VIRTUAL_POLL).await
                    }
                    other => return other,
                }
            },
        }
    }
}

/// The socket half the writer owns.
enum WriteSide {
    Tcp(tokio::net::tcp::OwnedWriteHalf),
    Virtual(Arc<dyn underpass_net::virtual_io::Stream>),
    Utp(Arc<crate::udp::UtpStream>),
}

impl WriteSide {
    async fn write_all(&mut self, mut data: &[u8]) -> std::io::Result<()> {
        match self {
            WriteSide::Tcp(s) => s.write_all(data).await,
            WriteSide::Utp(s) => s.write_all(data).await,
            WriteSide::Virtual(s) => {
                while !data.is_empty() {
                    match s.write(data) {
                        Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                        Ok(n) => data = &data[n..],
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            tokio::time::sleep(VIRTUAL_POLL).await
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
        }
    }
}

/// A peer connection whose socket the network runtime drives.
pub struct PeerLink {
    shared: Arc<Shared>,
    peer: SocketAddr,
    encrypted: bool,
    reader: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
    /// A tunnel stream is closed explicitly; a TCP socket closes when its
    /// halves drop with the tasks.
    tunnel: Option<Arc<dyn underpass_net::virtual_io::Stream>>,
    /// The connection is µTP, not TCP (FR-16).
    utp: bool,
    /// The peer-buffer reservation covering the credit and the send queue,
    /// once [`meter`](Self::meter) is called (NFR-7).
    meter: Option<Reservation>,
    /// The reader's starve count when the session last looked.
    starved_seen: u32,
    /// When the reader last ran into its credit.
    last_starved: Instant,
}

impl PeerLink {
    /// Start the tasks for a connection whose handshakes are done. `cipher`
    /// covers everything from here on, and `received` is what was read past
    /// the peer's handshake, already decrypted.
    pub(crate) fn start(
        io: Io,
        cipher: Option<Box<Cipher>>,
        received: Vec<u8>,
        peer: SocketAddr,
        rt: &tokio::runtime::Handle,
    ) -> Self {
        let shared = Arc::new(Shared {
            inbound: Mutex::new(Inbound::default()),
            held: AtomicUsize::new(received.len()),
            credit: AtomicUsize::new(INITIAL_CREDIT.max(received.len())),
            starved: AtomicU32::new(0),
            credit_back: Notify::new(),
            outbound: Mutex::new(Vec::new()),
            queued: AtomicUsize::new(0),
            outbound_ready: Notify::new(),
            write_failed: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        let encrypted = cipher.is_some();
        let (dec, enc) = match cipher {
            Some(c) => {
                let Cipher { enc, dec } = *c;
                (Some(dec), Some(enc))
            }
            None => (None, None),
        };
        let (read_side, write_side, tunnel) = match io {
            Io::Tcp(stream) => {
                let (r, w) = stream.into_split();
                (ReadSide::Tcp(r), WriteSide::Tcp(w), None)
            }
            Io::Virtual(stream) => {
                let stream: Arc<dyn underpass_net::virtual_io::Stream> = Arc::from(stream);
                (
                    ReadSide::Virtual(stream.clone()),
                    WriteSide::Virtual(stream.clone()),
                    Some(stream),
                )
            }
            Io::Utp(stream) => {
                let stream = Arc::new(stream);
                (ReadSide::Utp(stream.clone()), WriteSide::Utp(stream), None)
            }
        };
        let utp = matches!(read_side, ReadSide::Utp(_));
        let reader = rt.spawn(read_loop(read_side, dec, shared.clone(), received));
        let writer = rt.spawn(write_loop(write_side, enc, shared.clone()));
        Self {
            shared,
            peer,
            encrypted,
            reader,
            writer,
            tunnel,
            utp,
            meter: None,
            starved_seen: 0,
            last_starved: Instant::now(),
        }
    }

    /// True when this connection's traffic is encrypted.
    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    /// True when the connection runs over µTP rather than TCP.
    pub fn is_utp(&self) -> bool {
        self.utp
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        Some(self.peer)
    }

    /// Count this connection's buffers against `budget`'s peer buffer pool
    /// from now on (NFR-7). [`CONNECTION_BUFFER_BASELINE`] is reserved up
    /// front; false, leaving it unmetered, when the pool cannot cover it.
    pub fn meter(&mut self, budget: &'static Budget) -> bool {
        match budget.try_reserve(Pool::PeerBuffers, self.wanted(0).max(CONNECTION_BUFFER_BASELINE)) {
            Some(r) => {
                self.meter = Some(r);
                true
            }
            None => false,
        }
    }

    /// Bytes reserved for this connection's buffers, 0 when unmetered.
    pub fn reserved_bytes(&self) -> usize {
        self.meter.as_ref().map_or(0, Reservation::bytes)
    }

    /// The reader's credit, which bounds what it holds.
    pub fn read_credit(&self) -> usize {
        self.shared.credit.load(Ordering::Acquire)
    }

    /// Bytes read and not yet taken.
    pub fn read_held(&self) -> usize {
        self.shared.held.load(Ordering::Acquire)
    }

    /// The buffer bytes this link may hold with `more` to send.
    fn wanted(&self, more: usize) -> usize {
        self.read_credit() + self.pending_len() + more
    }

    /// Resize the reservation to `bytes`, never below the baseline. False
    /// when the pool refuses the growth.
    fn cover(&mut self, bytes: usize) -> bool {
        match self.meter.as_mut() {
            Some(m) => m.try_resize(bytes.max(CONNECTION_BUFFER_BASELINE)),
            None => true,
        }
    }

    /// Take one message the reader decoded, if there is one. An error is
    /// returned once every message before it has been taken.
    pub fn try_read_message(&mut self) -> Result<Option<Message>, TransportError> {
        let next = {
            let mut inbound = self.shared.lock_inbound();
            match inbound.messages.pop_front() {
                Some(m) => Ok(Some(m)),
                None => match inbound.end.take() {
                    Some(end) => Err(end.into_error()),
                    None => Ok(None),
                },
            }
        };
        match next? {
            Some((msg, bytes)) => {
                self.shared.held.fetch_sub(bytes, Ordering::AcqRel);
                self.shared.credit_back.notify_one();
                Ok(Some(msg))
            }
            None => {
                self.adjust_credit();
                Ok(None)
            }
        }
    }

    /// Grow the credit while the reader keeps waiting for it, and give it
    /// back once it has not for a while (NFR-5, NFR-7).
    fn adjust_credit(&mut self) {
        let starved = self.shared.starved.load(Ordering::Acquire);
        let credit = self.read_credit();
        if starved != self.starved_seen {
            self.starved_seen = starved;
            self.last_starved = Instant::now();
            if credit < MAX_CREDIT {
                let grown = (credit * 2).min(MAX_CREDIT);
                let queued = self.pending_len();
                if self.cover(grown + queued) {
                    self.shared.credit.store(grown, Ordering::Release);
                    self.shared.credit_back.notify_one();
                }
            }
        } else if credit > INITIAL_CREDIT
            && self.last_starved.elapsed() >= CREDIT_IDLE
            && self.read_held() <= INITIAL_CREDIT / 2
        {
            self.shared.credit.store(INITIAL_CREDIT, Ordering::Release);
        }
        // Give back what a burst of sending reserved once it has gone.
        let want = self.wanted(0).max(CONNECTION_BUFFER_BASELINE);
        if self.reserved_bytes() > want {
            let _ = self.cover(want);
        }
    }

    /// Make room to queue `bytes` more, if the peer buffer pool allows it
    /// (NFR-7). False means wait.
    pub fn reserve_room(&mut self, bytes: usize) -> bool {
        let want = self.wanted(bytes);
        if self.meter.as_ref().is_some_and(|m| m.bytes() >= want) {
            return true;
        }
        self.cover(want)
    }

    /// Queue bytes that are already framed (or are the handshake).
    fn queue(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if let Some(e) = self.write_error() {
            return Err(e);
        }
        self.shared.lock_outbound().extend_from_slice(bytes);
        self.shared.queued.fetch_add(bytes.len(), Ordering::AcqRel);
        self.shared.outbound_ready.notify_one();
        Ok(())
    }

    /// Send our handshake, before any message.
    pub fn send_handshake(&mut self, handshake: &[u8]) -> Result<(), TransportError> {
        self.queue(handshake)
    }

    /// Queue one message. `Ok(false)` when the peer buffer pool cannot hold
    /// it yet: nothing was queued, and the caller keeps it (NFR-7). An error
    /// when the peer has stopped reading and the queue would pass
    /// [`send_cap`].
    pub fn try_send_message(&mut self, msg: &Message) -> Result<bool, TransportError> {
        let bytes = encode_framed(msg).map_err(TransportError::Wire)?;
        if self.pending_len() + bytes.len() > send_cap() {
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "the peer is not reading; send buffer full",
            )));
        }
        if !self.reserve_room(bytes.len()) {
            return Ok(false);
        }
        self.queue(&bytes)?;
        Ok(true)
    }

    /// The writer's error, if it stopped. Nothing to flush here: the writer
    /// sends as soon as bytes are queued.
    pub fn flush_pending(&mut self) -> Result<(), TransportError> {
        match self.write_error() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn write_error(&self) -> Option<TransportError> {
        let failed = self.shared.write_failed.lock().unwrap_or_else(|e| e.into_inner());
        failed
            .as_ref()
            .map(|e| TransportError::Io(std::io::Error::new(e.kind(), e.to_string())))
    }

    /// Bytes queued and not yet written.
    pub fn pending_len(&self) -> usize {
        self.shared.queued.load(Ordering::Acquire)
    }
}

impl Drop for PeerLink {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.reader.abort();
        self.writer.abort();
        if let Some(stream) = &self.tunnel {
            stream.close();
        }
    }
}

/// Read, decrypt, frame and decode until the peer closes or breaks a rule.
///
/// Bytes are read straight into the frame buffer, never more than the
/// credit allows, so what the reader holds is what the reservation covers.
async fn read_loop(mut socket: ReadSide, mut dec: Option<Rc4>, shared: Arc<Shared>, mut buf: Vec<u8>) {
    loop {
        match deliver(&mut buf, &shared) {
            Ok(0) => {}
            Ok(_) => crate::net::wake(),
            Err(end) => return shared.end(end),
        }
        // Give back what a large message left behind (NFR-5).
        if buf.capacity() > INITIAL_CREDIT && buf.len() <= INITIAL_CREDIT / 2 {
            buf.shrink_to(INITIAL_CREDIT);
        }
        // Read no more than the credit allows.
        let room = loop {
            let notified = shared.credit_back.notified();
            let room = shared
                .credit
                .load(Ordering::Acquire)
                .saturating_sub(shared.held.load(Ordering::Acquire));
            if room > 0 {
                break room;
            }
            shared.starved.fetch_add(1, Ordering::AcqRel);
            crate::net::wake();
            notified.await;
        };
        let want = room.min(READ_CHUNK);
        let start = buf.len();
        buf.resize(start + want, 0);
        let n = match socket.read(&mut buf[start..]).await {
            Ok(0) => return shared.end(End::Closed),
            Ok(n) => n,
            Err(e) => return shared.end(End::Io(e)),
        };
        buf.truncate(start + n);
        if let Some(dec) = dec.as_mut() {
            dec.apply(&mut buf[start..]);
        }
        shared.held.fetch_add(n, Ordering::AcqRel);
    }
}

/// Queue every complete message in `buf` for the session. Returns how many.
fn deliver(buf: &mut Vec<u8>, shared: &Shared) -> Result<usize, End> {
    let mut at = 0;
    let mut out = Vec::new();
    let result = loop {
        let rest = &buf[at..];
        if rest.len() < 4 {
            break Ok(());
        }
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if len > MAX_MESSAGE_BYTES {
            // NFR-32: refused before the peer's claimed size is buffered.
            break Err(End::Oversized(len));
        }
        let frame = 4 + len as usize;
        if rest.len() < frame {
            break Ok(());
        }
        let msg = if len == 0 {
            Message::KeepAlive
        } else {
            match decode_body(&rest[4..frame]) {
                Ok(m) => m,
                Err(e) => break Err(End::Wire(e)),
            }
        };
        out.push((msg, frame));
        at += frame;
    };
    buf.drain(..at);
    let count = out.len();
    if count > 0 {
        shared.lock_inbound().messages.extend(out);
    }
    result.map(|()| count)
}

/// Encrypt and write what the session queues, until the link closes.
async fn write_loop(mut socket: WriteSide, mut enc: Option<Rc4>, shared: Arc<Shared>) {
    let mut batch = Vec::new();
    loop {
        let ready = shared.outbound_ready.notified();
        std::mem::swap(&mut *shared.lock_outbound(), &mut batch);
        if batch.is_empty() {
            if shared.closed.load(Ordering::Acquire) {
                return;
            }
            ready.await;
            continue;
        }
        if let Some(enc) = enc.as_mut() {
            enc.apply(&mut batch);
        }
        if let Err(e) = socket.write_all(&batch).await {
            *shared.write_failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            crate::net::wake();
            return;
        }
        let before = shared.queued.fetch_sub(batch.len(), Ordering::AcqRel);
        let after = before - batch.len();
        batch.clear();
        if batch.capacity() > TX_KEEP {
            batch.shrink_to(TX_KEEP);
        }
        // The session hands over upload blocks only while the queue is short,
        // so it is told when it gets short.
        let low = send_low_water();
        if before >= low && after < low {
            crate::net::wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use underpass_net::virtual_io::Stream;

    /// One end of an in-memory pipe, standing in for a stream inside the VPN
    /// tunnel: reads and writes never block, and say `WouldBlock` instead.
    struct Pipe {
        inbox: Arc<Mutex<VecDeque<u8>>>,
        outbox: Arc<Mutex<VecDeque<u8>>>,
        closed: Arc<AtomicBool>,
    }

    fn pipes() -> (Pipe, Pipe) {
        let (a, b) = (Arc::<Mutex<VecDeque<u8>>>::default(), Arc::<Mutex<VecDeque<u8>>>::default());
        let closed = Arc::new(AtomicBool::new(false));
        (
            Pipe { inbox: a.clone(), outbox: b.clone(), closed: closed.clone() },
            Pipe { inbox: b, outbox: a, closed },
        )
    }

    impl Stream for Pipe {
        fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut inbox = self.inbox.lock().unwrap();
            if inbox.is_empty() {
                if self.closed.load(Ordering::Acquire) {
                    return Ok(0);
                }
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let n = buf.len().min(inbox.len());
            for (slot, byte) in buf.iter_mut().zip(inbox.drain(..n)) {
                *slot = byte;
            }
            Ok(n)
        }
        fn write(&self, buf: &[u8]) -> std::io::Result<usize> {
            // Small writes, as a tunnel's window would allow.
            let n = buf.len().min(1500);
            self.outbox.lock().unwrap().extend(&buf[..n]);
            Ok(n)
        }
        fn peer(&self) -> SocketAddr {
            "10.0.0.1:6881".parse().unwrap()
        }
        fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }
    }

    fn wait_for(link: &mut PeerLink, n: usize) -> Vec<Message> {
        let until = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while got.len() < n {
            assert!(Instant::now() < until, "only {} of {n} arrived", got.len());
            match link.try_read_message() {
                Ok(Some(m)) => got.push(m),
                Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => panic!("{e}"),
            }
        }
        got
    }

    fn exchange(cipher: impl Fn(bool) -> Option<Box<Cipher>>) {
        let rt = crate::net::handle().expect("the runtime starts");
        let (a, b) = pipes();
        let peer = a.peer();
        let mut ours = PeerLink::start(Io::Virtual(Box::new(a)), cipher(true), Vec::new(), peer, rt);
        let mut theirs = PeerLink::start(Io::Virtual(Box::new(b)), cipher(false), Vec::new(), peer, rt);
        // More than the credit, so the reader waits for the session too.
        let blocks: Vec<Message> = (0..40u32)
            .map(|i| Message::Piece { index: 0, begin: i * 16384, block: vec![i as u8; 16384] })
            .collect();
        let mut sent = 0;
        let mut got = Vec::new();
        let until = Instant::now() + Duration::from_secs(10);
        while got.len() < blocks.len() {
            assert!(Instant::now() < until, "{} of {} arrived", got.len(), blocks.len());
            if sent < blocks.len() && ours.try_send_message(&blocks[sent]).unwrap() {
                sent += 1;
            }
            while let Ok(Some(m)) = theirs.try_read_message() {
                got.push(m);
            }
        }
        assert_eq!(got, blocks);
        // And back the other way.
        theirs.try_send_message(&Message::Have { index: 3 }).unwrap();
        assert_eq!(wait_for(&mut ours, 1), vec![Message::Have { index: 3 }]);
        // Closing one end ends the other's reads.
        drop(ours);
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < until, "the close was not seen");
            match theirs.try_read_message() {
                Err(TransportError::Closed) => break,
                Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[test]
    fn messages_cross_a_tunnel_stream() {
        exchange(|_| None);
    }

    #[test]
    fn messages_cross_a_tunnel_stream_encrypted() {
        let secret = [9u8; underpass_wire::mse::KEY_LEN];
        exchange(|initiator| Some(Box::new(Cipher::new(&secret, &[1; 20], initiator))));
    }
}
