//! The listen port's UDP socket, shared by µTP and the DHT, on the network
//! runtime (FR-16, FR-17, PLAN-architecture.md A4).
//!
//! A BitTorrent client is reachable on one UDP port as on one TCP port: µTP
//! peers dial it, and DHT nodes send it queries. One task reads the socket
//! and sorts what arrives. A µTP packet goes to its connection (or, for a
//! SYN, makes one); anything else is held for the DHT, and the engine is
//! woken to take it.
//!
//! Each µTP connection is a [`Connection`] behind a lock, with a small timer
//! task that sleeps until the connection's own next deadline (a retransmit,
//! a keep-alive) instead of being polled four times a second. To the code
//! above it is a [`UtpStream`]: read and write, as with a TCP socket, so the
//! encryption handshake, the BitTorrent handshake and the [`PeerLink`]'s
//! reader and writer are the ones TCP uses.
//!
//! µTP runs only on the native network stack. Through the embedded VPN a UDP
//! socket of the host's would carry peer traffic outside the tunnel, so
//! there µTP is off and the DHT keeps its own socket on the tunnel.
//!
//! [`PeerLink`]: crate::link::PeerLink

use crate::net::InboundOutcome;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use underpass_wire::utp::PacketType;
use underpass_wire::utp_conn::{Connection, State};

/// µTP connections one endpoint holds at once, inbound and outbound. A SYN
/// past this is ignored, so a flood of them costs a lookup each.
pub const MAX_UTP_CONNECTIONS: usize = 1024;
/// Datagrams held for the DHT before the oldest is dropped. The engine takes
/// them every pass; this only matters if it stops.
const MAX_HELD_FOR_DHT: usize = 4096;
/// How long a closed connection may linger to finish its FIN exchange.
const LINGER: Duration = Duration::from_secs(30);
/// The kernel buffers asked for on the UDP socket, each way.
const SOCKET_BUFFER: usize = 4 << 20;
/// Datagrams read before the connections they reached are answered.
const MAX_BATCH: usize = 256;
/// The largest datagram read.
const MAX_DATAGRAM: usize = 2048;

/// 0: TCP only. 1: TCP first, µTP after a failed dial. 2: µTP only.
static MODE: AtomicU8 = AtomicU8::new(1);
/// Connections that completed their BitTorrent opening, by transport.
static OPENED_TCP: AtomicU64 = AtomicU64::new(0);
static OPENED_UTP: AtomicU64 = AtomicU64::new(0);
static ENDPOINT: Mutex<Option<Arc<Endpoint>>> = Mutex::new(None);

/// Choose the peer protocol ([`underpass_core::tuning::UTP`]): 0 TCP only,
/// 1 TCP then µTP, 2 µTP only. With µTP off no µTP dial is made and an
/// inbound SYN is ignored; connections already open carry on.
pub fn set_mode(mode: u8) {
    MODE.store(mode.min(2), Ordering::Relaxed);
}

/// The peer protocol as [`set_mode`] takes it.
pub fn mode() -> u8 {
    MODE.load(Ordering::Relaxed)
}

/// The peer protocol in words, for the log.
pub fn mode_name() -> &'static str {
    match MODE.load(Ordering::Relaxed) {
        0 => "TCP",
        1 => "TCP, then µTP",
        _ => "µTP",
    }
}

/// Whether µTP may be used: it is on, and the network stack is the host's.
pub fn enabled() -> bool {
    MODE.load(Ordering::Relaxed) > 0 && !underpass_net::stack().embedded()
}

/// Whether the next dial to a peer goes over µTP, given how many dials to it
/// have failed. Both on: TCP first, then each in turn, so a peer that takes
/// only one of them is still reached (FR-16).
pub fn dial_over_utp(failures: u32) -> bool {
    let utp = match MODE.load(Ordering::Relaxed) {
        0 => false,
        1 => failures % 2 == 1,
        _ => true,
    };
    utp && enabled()
}

/// Count a connection that completed its opening.
pub fn note_opened(utp: bool) {
    let counter = if utp { &OPENED_UTP } else { &OPENED_TCP };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Connections opened since start, over TCP and over µTP.
pub fn opened() -> (u64, u64) {
    (OPENED_TCP.load(Ordering::Relaxed), OPENED_UTP.load(Ordering::Relaxed))
}

/// Where an accepted connection goes.
#[derive(Clone)]
enum Inbound {
    /// To the peer listener, once its BitTorrent opening has been read.
    Handshake(Sender<InboundOutcome>, Arc<crate::Config>),
    /// As a bare stream (tests).
    #[cfg(test)]
    Stream(tokio::sync::mpsc::UnboundedSender<UtpStream>),
}

/// The shared socket of one port.
pub struct Endpoint {
    socket: tokio::net::UdpSocket,
    port: u16,
    conns: Mutex<HashMap<(SocketAddr, u16), Arc<Entry>>>,
    /// Where an accepted µTP connection's opening goes, to be routed by the
    /// torrent it names; none until the peer listener takes the port.
    inbound: Mutex<Option<Inbound>>,
    /// Datagrams that are not µTP, for the DHT.
    held: Mutex<VecDeque<(SocketAddr, Vec<u8>)>>,
    /// Drop every nth datagram sent, to test recovery from loss.
    #[cfg(test)]
    drop_every: std::sync::atomic::AtomicU32,
    #[cfg(test)]
    sent: std::sync::atomic::AtomicU32,
}

struct Entry {
    inner: Mutex<Inner>,
    readable: Notify,
    writable: Notify,
    /// The deadline may have moved: the timer task looks again.
    changed: Notify,
}

struct Inner {
    conn: Connection,
    /// Delivered bytes the reader has not taken.
    rx: VecDeque<u8>,
    /// The stream is gone; the entry lingers only to finish closing.
    dropped: Option<Instant>,
}

/// The endpoint of `port`: the one already bound, or a new one. Whoever
/// needs the port first, the DHT or the peer listener, binds it, and the
/// other shares it. `None` when it cannot be had here: the VPN stack, no
/// runtime, or a port another program holds.
pub fn endpoint(port: u16) -> Option<Arc<Endpoint>> {
    if underpass_net::stack().embedded() || port == 0 {
        return None;
    }
    let mut slot = ENDPOINT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = slot.as_ref().filter(|e| e.port == port) {
        return Some(e.clone());
    }
    let endpoint = bind(port)?;
    underpass_log::startup!("µTP and the DHT share UDP port {port}");
    *slot = Some(endpoint.clone());
    Some(endpoint)
}

/// Take inbound µTP connections on `port`: each one's opening goes to
/// `inbound`, to be routed by the torrent it names (FR-16). Returns whether
/// the port could be had.
pub fn accept_on(port: u16, inbound: Sender<InboundOutcome>, config: Arc<crate::Config>) -> bool {
    match endpoint(port) {
        Some(e) => {
            *e.inbound.lock().unwrap_or_else(|e| e.into_inner()) = Some(Inbound::Handshake(inbound, config));
            true
        }
        None => false,
    }
}

fn bind(port: u16) -> Option<Arc<Endpoint>> {
    let rt = crate::net::handle()?;
    let addr = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, port));
    let std_socket = match underpass_net::stack().packets(addr) {
        Ok(underpass_net::PacketSocket::Native(s)) => s,
        Ok(_) => return None,
        Err(e) => {
            underpass_log::warn!("UDP port {port} could not be bound: {e}");
            return None;
        }
    };
    std_socket.set_nonblocking(true).ok()?;
    // The system's default buffers (64 KiB on Windows) hold under fifty
    // full packets: a window's burst overflows them and is lost before it is
    // read. A larger receive buffer is the difference between µTP running
    // at link speed and µTP resending a quarter of what it sends.
    let sock = socket2::SockRef::from(&std_socket);
    let _ = sock.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = sock.set_send_buffer_size(SOCKET_BUFFER);
    let _entered = rt.enter();
    let socket = tokio::net::UdpSocket::from_std(std_socket).ok()?;
    let port = socket.local_addr().ok()?.port();
    let endpoint = Arc::new(Endpoint {
        socket,
        port,
        conns: Mutex::new(HashMap::new()),
        inbound: Mutex::new(None),
        held: Mutex::new(VecDeque::new()),
        #[cfg(test)]
        drop_every: std::sync::atomic::AtomicU32::new(0),
        #[cfg(test)]
        sent: std::sync::atomic::AtomicU32::new(0),
    });
    rt.spawn(read_loop(Arc::downgrade(&endpoint)));
    Some(endpoint)
}

/// The endpoint to dial from: the shared one, or else one on a port of the
/// system's choosing, made on first use, which can dial but not be dialled.
fn dialler() -> Option<Arc<Endpoint>> {
    if underpass_net::stack().embedded() {
        return None;
    }
    let mut slot = ENDPOINT.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = bind(0);
    }
    slot.clone()
}

/// Forget the endpoint, so a later call binds again (a port change).
pub fn stop() {
    *ENDPOINT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

impl Endpoint {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Take the datagrams held for the DHT.
    pub fn take_held(&self) -> Vec<(SocketAddr, Vec<u8>)> {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect()
    }

    /// Send one datagram. A full socket buffer drops it, as the network
    /// would; µTP resends, and a DHT query is retried.
    pub fn send_to(&self, data: &[u8], to: SocketAddr) {
        #[cfg(test)]
        {
            let every = self.drop_every.load(Ordering::Relaxed);
            let n = self.sent.fetch_add(1, Ordering::Relaxed) + 1;
            if every > 0 && n.is_multiple_of(every) {
                return;
            }
        }
        let _ = self.socket.try_send_to(data, to);
    }

    /// µTP connections open now.
    pub fn connections(&self) -> usize {
        self.conns.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn send_all(&self, peer: SocketAddr, datagrams: Vec<Vec<u8>>) {
        for d in datagrams {
            self.send_to(&d, peer);
        }
    }

    /// Sort one datagram: to the DHT's queue, to its connection, or (a SYN)
    /// to a new one. Returns the connection it was fed to, whose answer is
    /// sent once the batch it came in has been read.
    fn dispatch(self: &Arc<Self>, datagram: &[u8], from: SocketAddr) -> Option<Arc<Entry>> {
        if !is_utp(datagram) {
            let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if held.len() >= MAX_HELD_FOR_DHT {
                held.pop_front();
            }
            held.push_back((from, datagram.to_vec()));
            drop(held);
            crate::net::wake();
            return None;
        }
        let header = underpass_wire::utp::decode(datagram).ok()?;
        let id = header.connection_id;
        let found = {
            let conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
            // A repeated SYN names the id the acceptor sends with; the entry
            // is kept under the one it receives on.
            let key = if header.packet_type == PacketType::Syn { id.wrapping_add(1) } else { id };
            conns.get(&(from, key)).cloned()
        };
        match found {
            Some(entry) => {
                Self::feed(&entry, datagram);
                Some(entry)
            }
            None if header.packet_type == PacketType::Syn => {
                self.accept(from, id, header.seq_nr);
                None
            }
            None => None,
        }
    }

    /// Hand a datagram to its connection, and wake the stream's reader.
    fn feed(entry: &Entry, datagram: &[u8]) {
        let mut g = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(bytes) = g.conn.on_datagram(datagram, Instant::now()) {
            if !bytes.is_empty() {
                g.rx.extend(bytes);
                let unread = g.rx.len();
                g.conn.set_unread(unread);
            }
        }
        drop(g);
        entry.readable.notify_one();
    }

    /// Send what a connection owes after a batch: one ack for all it read,
    /// and the data its acks let out. Wake the writer and the timer.
    fn answer(&self, entry: &Entry) {
        let (peer, out) = {
            let mut g = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.conn.peer(), g.conn.poll(Instant::now()))
        };
        self.send_all(peer, out);
        entry.writable.notify_one();
        entry.changed.notify_one();
    }

    fn accept(self: &Arc<Self>, from: SocketAddr, id: u16, seq: u16) {
        let Some(inbound) = self.inbound.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        if !enabled() || self.connections() >= MAX_UTP_CONNECTIONS {
            return;
        }
        // A SYN is one datagram and its source can be forged, so the
        // allowance per address is checked before any state is made
        // (PLAN-safety.md S5).
        if !crate::guard::admit_attempt(from) {
            return;
        }
        let conn = Connection::accept(from, id, seq, Instant::now());
        let Some(stream) = self.insert(conn) else {
            return;
        };
        match inbound {
            Inbound::Handshake(done, config) => {
                if let Some(rt) = crate::net::handle() {
                    let mode = config.encryption();
                    crate::net::spawn_receive(crate::mse::Io::Utp(stream), from, done, rt, mode);
                }
            }
            #[cfg(test)]
            Inbound::Stream(tx) => {
                let _ = tx.send(stream);
            }
        }
    }

    /// Register a connection, start its timer, and send its first packet.
    fn insert(self: &Arc<Self>, mut conn: Connection) -> Option<UtpStream> {
        let peer = conn.peer();
        let key = (peer, conn.recv_conn_id());
        let first = conn.poll(Instant::now());
        let entry = Arc::new(Entry {
            inner: Mutex::new(Inner { conn, rx: VecDeque::new(), dropped: None }),
            readable: Notify::new(),
            writable: Notify::new(),
            changed: Notify::new(),
        });
        {
            let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
            if conns.contains_key(&key) {
                return None;
            }
            conns.insert(key, entry.clone());
        }
        self.send_all(peer, first);
        let rt = crate::net::handle()?;
        rt.spawn(timer(self.clone(), key, entry.clone()));
        Some(UtpStream { entry, endpoint: self.clone(), peer })
    }
}

/// A µTP header's first byte is its type (0 to 4) and version (1). A DHT
/// message is a bencoded dictionary and starts with `d`.
fn is_utp(datagram: &[u8]) -> bool {
    datagram.len() >= underpass_wire::utp::HEADER_LEN
        && datagram[0] & 0x0f == 1
        && datagram[0] >> 4 <= 4
}

/// Read the socket until the endpoint is gone. The loop holds it weakly
/// between datagrams, so an endpoint no one uses (one replaced on a port
/// change) is dropped and its port freed.
async fn read_loop(endpoint: std::sync::Weak<Endpoint>) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        let Some(e) = endpoint.upgrade() else {
            return;
        };
        let ready = tokio::time::timeout(Duration::from_secs(5), e.socket.recv_from(&mut buf)).await;
        let first = match ready {
            Ok(Ok((n, from))) => e.dispatch(&buf[..n], from),
            // Windows reports an ICMP "port unreachable" for an earlier send
            // as a reset on the next read; it says nothing about this one.
            Ok(Err(err)) if err.kind() == io::ErrorKind::ConnectionReset => None,
            Ok(Err(_)) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                None
            }
            Err(_) => None,
        };
        // Read the rest of what has arrived before answering any of it, so a
        // burst of data is acked once rather than packet by packet.
        let mut touched: Vec<Arc<Entry>> = first.into_iter().collect();
        for _ in 0..MAX_BATCH {
            let entry = match e.socket.try_recv_from(&mut buf) {
                Ok((n, from)) => e.dispatch(&buf[..n], from),
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => None,
                Err(_) => break,
            };
            if let Some(entry) = entry {
                if !touched.iter().any(|t| Arc::ptr_eq(t, &entry)) {
                    touched.push(entry);
                }
            }
        }
        for entry in &touched {
            e.answer(entry);
        }
    }
}

/// Sleep until the connection's next deadline, poll it, and repeat; remove
/// it once it is over and its stream has gone.
async fn timer(endpoint: Arc<Endpoint>, key: (SocketAddr, u16), entry: Arc<Entry>) {
    loop {
        let (deadline, finished) = {
            let g = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            let over = matches!(g.conn.state(), State::Closed | State::Reset);
            let finished = g.dropped.is_some_and(|at| over || at.elapsed() >= LINGER);
            (g.conn.next_deadline(), finished)
        };
        if finished {
            endpoint.conns.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            return;
        }
        match deadline {
            Some(at) => {
                let at = tokio::time::Instant::from_std(at);
                tokio::select! {
                    _ = tokio::time::sleep_until(at) => {}
                    _ = entry.changed.notified() => continue,
                }
            }
            None => {
                // Over, with the stream still open: it learns on its next
                // read or write. A long sleep keeps the linger check alive.
                tokio::select! {
                    _ = tokio::time::sleep(LINGER) => {}
                    _ = entry.changed.notified() => {}
                }
                continue;
            }
        }
        let (peer, out, over) = {
            let mut g = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            let out = g.conn.poll(Instant::now());
            (g.conn.peer(), out, matches!(g.conn.state(), State::Reset | State::Closed))
        };
        endpoint.send_all(peer, out);
        if over {
            entry.readable.notify_one();
            entry.writable.notify_one();
        }
    }
}

/// Dial `addr` over µTP. Resolves once the peer has answered the SYN.
pub(crate) async fn connect(addr: SocketAddr) -> io::Result<UtpStream> {
    let endpoint = dialler().ok_or_else(|| io::Error::other("µTP is unavailable"))?;
    connect_from(endpoint, addr).await
}

async fn connect_from(endpoint: Arc<Endpoint>, addr: SocketAddr) -> io::Result<UtpStream> {
    if endpoint.connections() >= MAX_UTP_CONNECTIONS {
        return Err(io::Error::other("too many µTP connections"));
    }
    let mut stream = None;
    for _ in 0..8 {
        let id = underpass_wire::utp_conn::random_conn_id();
        if let Some(s) = endpoint.insert(Connection::connect(addr, id, Instant::now())) {
            stream = Some(s);
            break;
        }
    }
    let stream = stream.ok_or_else(|| io::Error::other("no free µTP connection id"))?;
    let entry = stream.entry.clone();
    loop {
        let notified = entry.writable.notified();
        {
            let g = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            match g.conn.state() {
                State::SynSent => {}
                State::Connected => return Ok(stream),
                // A peer that answered refused; one that never did is not
                // listening for µTP, or not there.
                _ if g.conn.stats().packets_received > 0 => {
                    return Err(io::ErrorKind::ConnectionRefused.into())
                }
                _ => return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer")),
            }
        }
        notified.await;
    }
}

/// One µTP connection as a byte stream.
pub struct UtpStream {
    entry: Arc<Entry>,
    endpoint: Arc<Endpoint>,
    peer: SocketAddr,
}

impl UtpStream {
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Read what has arrived, waiting for at least one byte; 0 is the end of
    /// the stream.
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let notified = self.entry.readable.notified();
            {
                let mut g = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !g.rx.is_empty() {
                    let n = buf.len().min(g.rx.len());
                    for (slot, byte) in buf.iter_mut().zip(g.rx.drain(..n)) {
                        *slot = byte;
                    }
                    let unread = g.rx.len();
                    g.conn.set_unread(unread);
                    if g.conn.has_output() {
                        // The window reopened: tell the peer now.
                        self.entry.changed.notify_one();
                    }
                    return Ok(n);
                }
                if g.conn.peer_fin_seen() || g.conn.state() == State::Closed {
                    return Ok(0);
                }
                if g.conn.state() == State::Reset {
                    return Err(io::ErrorKind::ConnectionReset.into());
                }
            }
            notified.await;
        }
    }

    /// Write all of `data`, waiting while the send queue is full.
    pub async fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let notified = self.entry.writable.notified();
            let (peer, out) = {
                let mut g = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
                let n = g
                    .conn
                    .write(data, Instant::now())
                    .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                data = &data[n..];
                (g.conn.peer(), g.conn.poll(Instant::now()))
            };
            self.endpoint.send_all(peer, out);
            self.entry.changed.notify_one();
            if !data.is_empty() {
                notified.await;
            }
        }
        Ok(())
    }

    /// The connection's counters.
    pub fn stats(&self) -> underpass_wire::utp_conn::Stats {
        self.entry.inner.lock().unwrap_or_else(|e| e.into_inner()).conn.stats()
    }

    /// Bytes written and not yet acked by the peer.
    pub fn unacked(&self) -> usize {
        self.entry.inner.lock().unwrap_or_else(|e| e.into_inner()).conn.send_buffered()
    }
}

impl Drop for UtpStream {
    fn drop(&mut self) {
        let now = Instant::now();
        let (peer, out) = {
            let mut g = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.dropped = Some(now);
            match g.conn.state() {
                State::Connected => {
                    let _ = g.conn.close(now);
                }
                State::SynSent => g.conn.reset(now),
                _ => {}
            }
            (g.conn.peer(), g.conn.poll(now))
        };
        self.endpoint.send_all(peer, out);
        self.entry.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utp_and_dht_datagrams_are_told_apart() {
        let mut syn = vec![0u8; 20];
        syn[0] = 0x41;
        assert!(is_utp(&syn));
        assert!(!is_utp(b"d1:ad2:id20:abcdefghij0123456789e1:q4:ping1:t2:aa1:y1:qe"));
        assert!(!is_utp(&syn[..10]));
    }

    /// Send `size` bytes from one endpoint to another over loopback, with
    /// every `drop_every`th datagram each side sends lost, and return how
    /// long it took and the sender's retransmits.
    fn transfer(size: usize, drop_every: u32) -> (Duration, Vec<u8>, Vec<u8>) {
        let rt = crate::net::handle().unwrap();
        let (a, b) = (bind(0).unwrap(), bind(0).unwrap());
        a.drop_every.store(drop_every, Ordering::Relaxed);
        b.drop_every.store(drop_every, Ordering::Relaxed);
        let (tx, mut accepted) = tokio::sync::mpsc::unbounded_channel();
        *b.inbound.lock().unwrap() = Some(Inbound::Stream(tx));
        let to = SocketAddr::from(([127, 0, 0, 1], b.port()));
        let data: Vec<u8> = (0..size).map(|i| (i * 7 + i / 1000) as u8).collect();
        let sent = data.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let start = Instant::now();
            let stream = connect_from(a.clone(), to).await.expect("connected");
            let writer = tokio::spawn(async move {
                stream.write_all(&sent).await.unwrap();
                // Hold the stream open until everything is acked, as a peer
                // link does, then close it.
                while stream.unacked() > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                eprintln!("sender {:?}", stream.stats());
            });
            let peer = accepted.recv().await.unwrap();
            let mut got = Vec::with_capacity(size);
            let mut buf = vec![0u8; 64 * 1024];
            while got.len() < size {
                let n = peer.read(&mut buf).await.unwrap();
                assert!(n > 0, "the stream ended early at {}", got.len());
                got.extend_from_slice(&buf[..n]);
            }
            writer.await.unwrap();
            let _ = done_tx.send((start.elapsed(), got));
        });
        let (took, got) = done_rx.recv_timeout(Duration::from_secs(120)).expect("the transfer finished");
        (took, got, data)
    }

    #[test]
    fn a_stream_crosses_loopback() {
        let (took, got, data) = transfer(8 << 20, 0);
        assert!(got == data, "the bytes arrived intact and in order");
        eprintln!("8 MiB over µTP loopback in {took:?}");
    }

    /// The same transfer over TCP on loopback, for comparison.
    #[test]
    fn the_same_transfer_over_tcp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let rt = crate::net::handle().unwrap();
        let size = 8usize << 20;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let to = listener.local_addr().unwrap();
            let start = Instant::now();
            tokio::spawn(async move {
                let mut s = tokio::net::TcpStream::connect(to).await.unwrap();
                s.write_all(&vec![7u8; size]).await.unwrap();
            });
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut got = 0;
            let mut buf = vec![0u8; 64 * 1024];
            while got < size {
                got += peer.read(&mut buf).await.unwrap();
            }
            let _ = done_tx.send(start.elapsed());
        });
        let took = done_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        eprintln!("8 MiB over TCP loopback in {took:?}");
    }

    #[test]
    fn a_stream_survives_two_percent_loss() {
        let (took, got, data) = transfer(8 << 20, 50);
        assert!(got == data, "the bytes arrived intact and in order");
        eprintln!("8 MiB over µTP loopback, 2% loss, in {took:?}");
    }
}
