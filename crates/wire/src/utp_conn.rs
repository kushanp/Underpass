//! The µTP connection: handshake, send and receive buffers, acks,
//! retransmission, and the state machine that ties them together (FR-16,
//! BEP 29).
//!
//! A µTP connection carries a byte stream, so it needs the machinery TCP has:
//! a send buffer of whole packets, a receive buffer that reassembles
//! out-of-order arrivals, acks in both directions, and retransmission. What it
//! does *not* have is a kernel doing any of it: every byte here goes out as a
//! datagram this client builds itself. It is transport-free: datagrams come
//! in through [`Connection::on_datagram`] and go out through
//! [`Connection::poll`], and [`Connection::next_deadline`] says when `poll`
//! next has timed work, so a driver can sleep until then.
//!
//! What BEP 29 fixes, and libutp (the reference every BitTorrent client
//! interoperates with) does:
//!
//! - **Two sequence spaces.** `seq_nr` is the next number this side sends;
//!   `ack_nr` is the last number received in order from the peer. Every
//!   packet carries both. Data and FIN consume a sequence number; a bare
//!   `ST_STATE` ack does not, and carries the next number to be sent.
//! - **Connection ids are directional.** The initiator picks `X`, receives on
//!   `X` and sends on `X + 1`; its SYN carries `X`. The acceptor receives on
//!   `X + 1` and sends on `X`.
//! - **The handshake.** The initiator's SYN is sequence 1. The acceptor picks
//!   a random sequence number, answers with an `ST_STATE` that acks 1 and
//!   carries that number, and its first data packet uses it; so the
//!   initiator takes `ack_nr = seq_nr - 1` from the answer.
//! - **Timestamps.** Every packet carries the sender's microsecond clock, and
//!   `timestamp_difference` is the receiver's clock minus the last such
//!   value it saw: the one-way delay the other side's congestion control
//!   works from.
//! - **Selective acks.** An ack sent while packets are held out of order
//!   names them in a bitmask starting at `ack_nr + 2`.
//! - **Loss.** Three duplicate acks, or three packets selectively acked past
//!   a hole, resend the hole and halve the window, at most once per window.
//!   A timeout resends the oldest packet, shrinks the window to one packet
//!   and doubles the timeout; a few in a row end the connection.

use crate::utp::{self, Extension, Header, PacketType, MAX_PAYLOAD, MIN_PAYLOAD, VERSION};
use crate::utp_cc::{Congestion, Rtt, Timeout};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// The most a connection holds for the reader: bytes delivered and not yet
/// read, plus packets held out of order. It is the window advertised to the
/// peer, which caps what it may send (§5.2, NFR-8).
pub const MAX_RECEIVE_BUFFER: usize = 512 * 1024;
/// The most application bytes queued for sending, packetised or not. Beyond
/// this, writes are refused, so a stalled peer cannot grow the queue
/// (NFR-7).
pub const MAX_SEND_BUFFER: usize = 1024 * 1024;
/// The receive window advertised to a peer before anything is buffered.
pub const ADVERTISED_WINDOW: u32 = MAX_RECEIVE_BUFFER as u32;
/// How far ahead of `ack_nr` a packet may be and still be held. Anything
/// further is outside any window the peer could have, and is dropped.
const REORDER_LIMIT: u16 = 1024;
/// An idle connection sends a bare ack this often, so a NAT keeps its
/// mapping and the peer knows it is alive.
pub const KEEPALIVE: Duration = Duration::from_secs(29);
/// Selectively acked packets past a hole that make it count as lost.
const SACK_LOSS: usize = 3;
/// Data packets received before an ack goes out, however many more are
/// waiting to be read.
const ACK_EVERY: u32 = 4;
/// Packets one ack may have resent as lost.
const MAX_FAST_RESENDS: usize = 8;
/// Duplicate acks that make the oldest unacked packet count as lost.
const DUPLICATE_ACKS: u32 = 3;

/// Where a connection is in its life (BEP 29, "connection setup").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Our SYN has gone out; no reply yet.
    SynSent,
    /// Connected. Payload flows both ways.
    Connected,
    /// We asked to close: our FIN goes out once what is queued has.
    Closing,
    /// Both directions are finished and acked.
    Closed,
    /// The peer reset the connection, or it timed out.
    Reset,
}

/// A packet sent and not yet acked. The payload is kept, and the header is
/// built again on each send, so a resend carries a fresh timestamp and ack
/// while keeping its sequence number (BEP 29).
#[derive(Debug, Clone)]
struct SendPacket {
    seq: u16,
    kind: PacketType,
    payload: Vec<u8>,
    sent_at: Instant,
    /// How many times it has gone out; only a packet sent once gives a
    /// round-trip sample.
    sends: u32,
}

/// A µTP connection.
pub struct Connection {
    state: State,
    /// The id this connection transmits with.
    send_conn_id: u16,
    /// The id this connection receives on.
    recv_conn_id: u16,
    peer: std::net::SocketAddr,
    /// The next sequence number to send.
    seq_nr: u16,
    /// The last sequence number received in order from the peer.
    ack_nr: u16,
    /// The window the peer last advertised, in bytes.
    peer_window: u32,
    /// Packets in flight, oldest first.
    in_flight: VecDeque<SendPacket>,
    /// Payload bytes of `in_flight`.
    in_flight_bytes: usize,
    /// Application bytes accepted and not yet packetised.
    queue: VecDeque<u8>,
    /// Packets received ahead of `ack_nr + 1`, by sequence number.
    reorder: HashMap<u16, Vec<u8>>,
    reorder_bytes: usize,
    /// Bytes delivered to the reader and not yet read, which the caller
    /// reports through [`Connection::set_unread`]; they count against the
    /// advertised window.
    unread: usize,
    /// The peer's FIN, by sequence number, once it has arrived.
    eof_seq: Option<u16>,
    /// True once every byte up to the peer's FIN has been delivered.
    peer_fin: bool,
    /// The sequence number of our FIN, once sent.
    fin_seq: Option<u16>,
    congestion: Congestion,
    rtt: Rtt,
    timeout: Timeout,
    /// When the retransmit timer fires, while anything is in flight.
    rto_at: Option<Instant>,
    /// Our clock minus the peer's timestamp, from its last packet.
    reply_micro: u32,
    /// The peer's last ack number, for counting duplicates.
    last_ack_seen: u16,
    duplicate_acks: u32,
    /// The window is halved for at most one loss among the packets in
    /// flight when it was last halved: a loss at or before this point is the
    /// same loss.
    loss_point: u16,
    /// An ack is owed for something received.
    ack_due: bool,
    /// Data packets received since an ack last went out.
    unacked_received: u32,
    /// When anything was last sent, for the keep-alive.
    last_send: Instant,
    /// Datagrams to hand out on the next `poll`.
    outbox: Vec<Vec<u8>>,
    stats: Stats,
}

/// Counters for §5.4 and for deciding when a connection is healthy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub retransmits: u64,
    pub timeouts: u64,
    pub resets: u64,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConnError {
    #[error("the connection is not open")]
    NotOpen,
    #[error("the send buffer is full")]
    SendBufferFull,
    #[error("a datagram does not belong to this connection")]
    WrongConnection,
    #[error("a packet from {0} bytes exceeds the payload cap")]
    PayloadTooLarge(usize),
}

/// `a` comes before `b` in the wrapping sequence space.
fn seq_lt(a: u16, b: u16) -> bool {
    a != b && b.wrapping_sub(a) < 0x8000
}

fn seq_le(a: u16, b: u16) -> bool {
    a == b || seq_lt(a, b)
}

impl Connection {
    /// Start a connection to `peer` as the initiator, receiving on
    /// `conn_id`. The SYN is queued; the first `poll` sends it.
    pub fn connect(peer: std::net::SocketAddr, conn_id: u16, now: Instant) -> Self {
        let mut conn = Self::new(peer, conn_id.wrapping_add(1), conn_id, now);
        conn.state = State::SynSent;
        conn.seq_nr = 1;
        conn.send_new(PacketType::Syn, Vec::new(), now);
        conn
    }

    /// Answer a peer's SYN as the acceptor. `their_conn_id` and
    /// `their_seq_nr` are the SYN's; the answering `ST_STATE` is queued.
    pub fn accept(peer: std::net::SocketAddr, their_conn_id: u16, their_seq_nr: u16, now: Instant) -> Self {
        let mut conn = Self::new(peer, their_conn_id, their_conn_id.wrapping_add(1), now);
        conn.state = State::Connected;
        conn.seq_nr = random_conn_id();
        conn.ack_nr = their_seq_nr;
        conn.last_ack_seen = conn.seq_nr.wrapping_sub(1);
        conn.loss_point = conn.seq_nr.wrapping_sub(1);
        conn.send_ack(now);
        conn
    }

    fn new(peer: std::net::SocketAddr, send_conn_id: u16, recv_conn_id: u16, now: Instant) -> Self {
        Self {
            state: State::Connected,
            send_conn_id,
            recv_conn_id,
            peer,
            seq_nr: 1,
            ack_nr: 0,
            peer_window: ADVERTISED_WINDOW,
            in_flight: VecDeque::new(),
            in_flight_bytes: 0,
            queue: VecDeque::new(),
            reorder: HashMap::new(),
            reorder_bytes: 0,
            unread: 0,
            eof_seq: None,
            peer_fin: false,
            fin_seq: None,
            congestion: Congestion::default(),
            rtt: Rtt::default(),
            timeout: Timeout::default(),
            rto_at: None,
            reply_micro: 0,
            last_ack_seen: 0,
            duplicate_acks: 0,
            loss_point: 0,
            ack_due: false,
            unacked_received: 0,
            last_send: now,
            outbox: Vec::new(),
            stats: Stats::default(),
        }
    }

    /// The connection id this side receives on.
    pub fn recv_conn_id(&self) -> u16 {
        self.recv_conn_id
    }

    /// The connection id this side sends with.
    pub fn send_conn_id(&self) -> u16 {
        self.send_conn_id
    }

    /// Whether the peer's FIN has arrived and every byte before it has been
    /// delivered: the end of the stream.
    pub fn peer_fin_seen(&self) -> bool {
        self.peer_fin
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn peer(&self) -> std::net::SocketAddr {
        self.peer
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// How many more application bytes `write` would take now.
    pub fn send_window_bytes(&self) -> usize {
        MAX_SEND_BUFFER.saturating_sub(self.queue.len() + self.in_flight_bytes)
    }

    /// Bytes accepted and not yet acked by the peer.
    pub fn send_buffered(&self) -> usize {
        self.queue.len() + self.in_flight_bytes
    }

    /// Report how many delivered bytes the reader still holds, so the
    /// advertised window leaves room for them.
    pub fn set_unread(&mut self, bytes: usize) {
        let before = self.window();
        self.unread = bytes;
        // A window that opens from nearly shut is worth telling the peer at
        // once, or it waits for its own timeout to probe.
        if before < MAX_PAYLOAD as u32 && self.window() >= MAX_PAYLOAD as u32 {
            self.ack_due = true;
        }
    }

    /// Queue application bytes. Returns how many were taken, which is fewer
    /// than offered once [`MAX_SEND_BUFFER`] is reached; the rest is offered
    /// again later. Packets go out as the window allows.
    pub fn write(&mut self, data: &[u8], now: Instant) -> Result<usize, ConnError> {
        if self.state != State::Connected {
            return Err(ConnError::NotOpen);
        }
        let take = data.len().min(self.send_window_bytes());
        self.queue.extend(&data[..take]);
        self.transmit(now);
        Ok(take)
    }

    /// Close the sending direction: a FIN follows what is queued (BEP 29,
    /// `ST_FIN`).
    pub fn close(&mut self, now: Instant) -> Result<(), ConnError> {
        if self.state != State::Connected {
            return Err(ConnError::NotOpen);
        }
        self.state = State::Closing;
        self.transmit(now);
        Ok(())
    }

    /// Abort the connection with a reset (BEP 29, `ST_RESET`).
    pub fn reset(&mut self, now: Instant) {
        if matches!(self.state, State::Reset | State::Closed) {
            return;
        }
        let header = self.header(PacketType::Reset, self.seq_nr);
        self.emit(header.encode(), now);
        self.state = State::Reset;
        self.in_flight.clear();
        self.in_flight_bytes = 0;
        self.queue.clear();
        self.rto_at = None;
    }

    /// Feed one datagram in. Returns the bytes that became deliverable, in
    /// order.
    pub fn on_datagram(&mut self, datagram: &[u8], now: Instant) -> Result<Vec<u8>, ConnError> {
        let header = utp::decode(datagram).map_err(|_| ConnError::WrongConnection)?;
        // A repeated SYN reaches an acceptor on the id it sends with: the
        // peer did not get the answer, so it is sent again.
        if header.packet_type == PacketType::Syn {
            if header.connection_id == self.send_conn_id && self.state != State::SynSent {
                self.ack_due = true;
                return Ok(Vec::new());
            }
            return Err(ConnError::WrongConnection);
        }
        if header.connection_id != self.recv_conn_id {
            return Err(ConnError::WrongConnection);
        }
        if matches!(self.state, State::Reset | State::Closed) {
            return Ok(Vec::new());
        }
        self.stats.packets_received += 1;
        self.reply_micro = now_microseconds().wrapping_sub(header.timestamp_us);
        self.peer_window = header.window_size;
        if header.packet_type == PacketType::Reset {
            self.stats.resets += 1;
            self.state = State::Reset;
            self.rto_at = None;
            return Ok(Vec::new());
        }
        if self.state == State::SynSent {
            if header.packet_type != PacketType::State {
                return Ok(Vec::new());
            }
            // The answer carries the acceptor's next sequence number; its
            // first data packet uses it.
            self.ack_nr = header.seq_nr.wrapping_sub(1);
            self.state = State::Connected;
        }

        self.on_ack(&header, now);

        let mut delivered = Vec::new();
        if matches!(header.packet_type, PacketType::Data | PacketType::Fin) {
            let payload = header.payload(datagram);
            if payload.len() > MAX_PAYLOAD {
                return Err(ConnError::PayloadTooLarge(payload.len()));
            }
            self.ack_due = true;
            self.unacked_received += 1;
            let seq = header.seq_nr;
            let ahead = seq.wrapping_sub(self.ack_nr);
            if seq_lt(self.ack_nr, seq) && ahead <= REORDER_LIMIT {
                if header.packet_type == PacketType::Fin {
                    self.eof_seq = Some(seq);
                }
                if !self.reorder.contains_key(&seq)
                    && self.reorder_bytes + payload.len() <= MAX_RECEIVE_BUFFER
                {
                    self.stats.bytes_received += payload.len() as u64;
                    self.reorder_bytes += payload.len();
                    self.reorder.insert(seq, payload.to_vec());
                }
                while let Some(data) = self.reorder.remove(&self.ack_nr.wrapping_add(1)) {
                    self.reorder_bytes -= data.len();
                    self.ack_nr = self.ack_nr.wrapping_add(1);
                    delivered.extend_from_slice(&data);
                }
                if self.eof_seq == Some(self.ack_nr) {
                    self.peer_fin = true;
                    self.reorder.clear();
                    self.reorder_bytes = 0;
                }
            }
        }
        self.finish_if_done();
        self.transmit(now);
        // A batch of datagrams is answered with one ack, but not a batch the
        // size of the window: if that one ack were lost the sender would wait
        // out its timer. An ack every few packets keeps it moving.
        if self.unacked_received >= ACK_EVERY && self.ack_due {
            self.send_ack(now);
        }
        Ok(delivered)
    }

    /// Process the ack, selective ack and delay sample a packet carries.
    fn on_ack(&mut self, header: &Header, now: Instant) {
        let acked_before = self.in_flight.len();
        let mut acked_bytes = 0usize;
        let mut newest_sample = None;
        let sack = header.sack().map(<[u16]>::to_vec).unwrap_or_default();
        let next = self.seq_nr;
        self.in_flight.retain(|p| {
            let acked = (seq_le(p.seq, header.ack_nr) && seq_lt(header.ack_nr, next)) || sack.contains(&p.seq);
            if acked {
                acked_bytes += p.payload.len();
                if p.sends == 1 {
                    newest_sample = Some(now.saturating_duration_since(p.sent_at));
                }
            }
            !acked
        });
        self.in_flight_bytes -= acked_bytes;
        let progressed = self.in_flight.len() < acked_before;
        if let Some(rtt) = newest_sample {
            self.rtt.sample(rtt);
        }
        if progressed {
            self.congestion.on_delay_sample(header.timestamp_diff_us, acked_before, now);
            self.timeout.on_packet_received(&self.rtt);
            self.duplicate_acks = 0;
            self.rto_at = self.in_flight.front().map(|_| now + self.timeout.current);
        } else if header.packet_type == PacketType::State
            && header.ack_nr == self.last_ack_seen
            && !self.in_flight.is_empty()
        {
            self.duplicate_acks += 1;
        }
        self.last_ack_seen = header.ack_nr;

        // Three duplicate acks make the oldest packet lost; a selective ack
        // makes lost every hole it reports three packets past.
        let duplicates = self.duplicate_acks >= DUPLICATE_ACKS;
        if duplicates {
            self.duplicate_acks = 0;
        }
        if duplicates || !sack.is_empty() {
            self.fast_retransmit(&sack, duplicates, now);
        }
    }

    /// Resend the packets counted lost, up to [`MAX_FAST_RESENDS`] at once,
    /// and halve the window once for the loss. A packet already resent is
    /// sent again only when its resend has had a round trip to be acked and
    /// was not: it was lost too.
    fn fast_retransmit(&mut self, sack: &[u16], duplicates: bool, now: Instant) {
        let patience = self.rtt.rtt + self.rtt.variance;
        let mut resent = 0;
        for i in 0..self.in_flight.len() {
            let packet = &self.in_flight[i];
            let past = sack.iter().filter(|s| seq_lt(packet.seq, **s)).count();
            // Packets later in flight have fewer acked past them.
            if past < SACK_LOSS && !(i == 0 && duplicates) {
                break;
            }
            if packet.sends > 1 && now.saturating_duration_since(packet.sent_at) < patience {
                continue;
            }
            if seq_lt(self.loss_point, packet.seq) {
                self.congestion.on_loss();
                self.loss_point = self.seq_nr.wrapping_sub(1);
            }
            self.resend(i, now);
            resent += 1;
            if resent >= MAX_FAST_RESENDS {
                break;
            }
        }
    }

    /// Send what is due: a timeout's resend, queued data the windows allow,
    /// our FIN, and an ack when one is owed. Returns the datagrams.
    pub fn poll(&mut self, now: Instant) -> Vec<Vec<u8>> {
        if !matches!(self.state, State::Reset | State::Closed) {
            if self.rto_at.is_some_and(|at| now >= at) {
                self.on_timeout(now);
            }
            if self.state != State::Reset {
                self.transmit(now);
                if self.state != State::SynSent
                    && now.saturating_duration_since(self.last_send) >= KEEPALIVE
                {
                    self.ack_due = true;
                }
            }
        }
        // A connection that has just closed still owes the ack of the FIN
        // that closed it.
        if self.ack_due && self.state != State::Reset {
            self.send_ack(now);
        }
        std::mem::take(&mut self.outbox)
    }

    fn on_timeout(&mut self, now: Instant) {
        self.stats.timeouts += 1;
        self.timeout.on_expired();
        if self.timeout.is_dead() {
            self.state = State::Reset;
            self.rto_at = None;
            return;
        }
        self.congestion.on_timeout();
        self.loss_point = self.seq_nr.wrapping_sub(1);
        if !self.in_flight.is_empty() {
            self.resend(0, now);
        }
        self.rto_at = Some(now + self.timeout.current);
    }

    /// When `poll` next has work: now, if anything is owed; the retransmit
    /// timer; or the keep-alive. `None` once the connection is over and
    /// nothing is left to send.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.ack_due || !self.outbox.is_empty() {
            return Some(self.last_send);
        }
        if matches!(self.state, State::Reset | State::Closed) {
            return None;
        }
        let keepalive = (self.state != State::SynSent).then(|| self.last_send + KEEPALIVE);
        match (self.rto_at, keepalive) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether anything is waiting to go out on the next `poll`.
    pub fn has_output(&self) -> bool {
        !self.outbox.is_empty() || self.ack_due
    }

    /// Kept for callers that drained delivered bytes separately; delivery
    /// happens in [`on_datagram`](Self::on_datagram), so this is empty.
    pub fn take_received(&mut self, _now: Instant) -> Vec<u8> {
        Vec::new()
    }

    /// Whether held out-of-order packets fill half the receive buffer: a
    /// peer that never fills the gap is not coming.
    pub fn receive_stalled(&self) -> bool {
        self.reorder_bytes >= MAX_RECEIVE_BUFFER / 2
    }

    /// Packetise queued bytes while the congestion window and the peer's
    /// window allow, then the FIN once the queue is empty.
    fn transmit(&mut self, now: Instant) {
        if !matches!(self.state, State::Connected | State::Closing) {
            return;
        }
        while !self.queue.is_empty() && self.window_open(MAX_PAYLOAD.min(self.queue.len())) {
            let n = MAX_PAYLOAD.min(self.queue.len());
            let payload: Vec<u8> = self.queue.drain(..n).collect();
            self.send_new(PacketType::Data, payload, now);
        }
        if self.state == State::Closing && self.queue.is_empty() && self.fin_seq.is_none() {
            self.fin_seq = Some(self.seq_nr);
            self.send_new(PacketType::Fin, Vec::new(), now);
        }
    }

    /// Whether `bytes` more may go out now. One packet is always allowed
    /// when nothing is in flight, so a window shut by a timeout probes again.
    fn window_open(&self, bytes: usize) -> bool {
        if self.in_flight.is_empty() {
            return true;
        }
        self.in_flight.len() < self.congestion.max_window()
            && self.in_flight_bytes + bytes <= self.peer_window as usize
    }

    /// The window to advertise: what is left of the receive buffer.
    fn window(&self) -> u32 {
        MAX_RECEIVE_BUFFER.saturating_sub(self.unread + self.reorder_bytes) as u32
    }

    /// A header with this connection's current fields. `seq` is the packet's
    /// own number, or for a bare ack the next one to be sent.
    fn header(&self, kind: PacketType, seq: u16) -> Header {
        let id = if kind == PacketType::Syn { self.recv_conn_id } else { self.send_conn_id };
        let mut h = Header::new(kind, id);
        h.version = VERSION;
        h.timestamp_us = now_microseconds();
        h.timestamp_diff_us = self.reply_micro;
        h.window_size = self.window();
        h.seq_nr = seq;
        h.ack_nr = self.ack_nr;
        if kind == PacketType::State && !self.reorder.is_empty() {
            let base = self.ack_nr.wrapping_add(2);
            let mut held: Vec<u16> = self
                .reorder
                .keys()
                .copied()
                .filter(|s| s.wrapping_sub(base) < 32 * 8)
                .collect();
            held.sort_by_key(|s| s.wrapping_sub(base));
            if !held.is_empty() {
                h.extensions.push(Extension::Sack(held));
            }
        }
        h
    }

    /// Send a packet that takes the next sequence number.
    fn send_new(&mut self, kind: PacketType, payload: Vec<u8>, now: Instant) {
        let seq = self.seq_nr;
        self.seq_nr = self.seq_nr.wrapping_add(1);
        let mut datagram = self.header(kind, seq).encode();
        datagram.extend_from_slice(&payload);
        self.stats.bytes_sent += payload.len() as u64;
        self.in_flight_bytes += payload.len();
        self.in_flight.push_back(SendPacket { seq, kind, payload, sent_at: now, sends: 1 });
        if self.rto_at.is_none() {
            self.rto_at = Some(now + self.timeout.current);
        }
        // A data packet carries the ack, so none is owed separately, unless
        // packets are held out of order and only an ack can name them.
        if self.reorder.is_empty() {
            self.ack_due = false;
            self.unacked_received = 0;
        }
        self.emit(datagram, now);
    }

    /// Send the packet at `index` of `in_flight` again.
    fn resend(&mut self, index: usize, now: Instant) {
        let (kind, seq) = (self.in_flight[index].kind, self.in_flight[index].seq);
        let mut datagram = self.header(kind, seq).encode();
        datagram.extend_from_slice(&self.in_flight[index].payload);
        let packet = &mut self.in_flight[index];
        packet.sent_at = now;
        packet.sends += 1;
        self.stats.retransmits += 1;
        self.emit(datagram, now);
    }

    fn send_ack(&mut self, now: Instant) {
        let datagram = self.header(PacketType::State, self.seq_nr).encode();
        self.ack_due = false;
        self.unacked_received = 0;
        self.emit(datagram, now);
    }

    fn emit(&mut self, datagram: Vec<u8>, now: Instant) {
        self.stats.packets_sent += 1;
        self.last_send = now;
        self.outbox.push(datagram);
    }

    /// Both directions are over once our FIN is acked and the peer's has
    /// been delivered.
    fn finish_if_done(&mut self) {
        let fin_acked = self.fin_seq.is_some() && self.in_flight.is_empty();
        if fin_acked && self.peer_fin {
            self.state = State::Closed;
            self.rto_at = None;
        }
    }
}

/// The wall clock in microseconds, the resolution BEP 29 asks for. It wraps,
/// and only differences of it are used.
fn now_microseconds() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u32)
        .unwrap_or(0)
}

/// A random 16-bit connection id, never zero.
///
/// BEP 29 has the initiator pick a random id and lets a collision fail the
/// connection naturally, which is cheaper than probing for a free one.
pub fn random_conn_id() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static COUNTER: AtomicU16 = AtomicU16::new(0x4D17);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mixed = (nanos as u16) ^ (nanos >> 16) as u16 ^ COUNTER.fetch_add(0x9E37, Ordering::Relaxed);
    mixed.max(1)
}

/// The smallest payload a packet may carry, for MTU probing.
pub const fn min_payload() -> usize {
    MIN_PAYLOAD
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// Move every datagram from `from` to `to`, dropping those `drop` picks,
    /// and collect what `to` delivered.
    fn deliver(from: &mut Connection, to: &mut Connection, now: Instant, mut drop: impl FnMut(usize) -> bool) -> Vec<u8> {
        let mut got = Vec::new();
        for (i, d) in from.poll(now).into_iter().enumerate() {
            if !drop(i) {
                got.extend(to.on_datagram(&d, now).unwrap_or_default());
            }
        }
        got
    }

    fn pair() -> (Connection, Connection, Instant) {
        let now = Instant::now();
        let mut a = Connection::connect(addr(2), 0x1000, now);
        let syn = a.poll(now);
        assert_eq!(syn.len(), 1);
        let h = utp::decode(&syn[0]).unwrap();
        assert_eq!((h.packet_type, h.connection_id, h.seq_nr), (PacketType::Syn, 0x1000, 1));
        let mut b = Connection::accept(addr(1), h.connection_id, h.seq_nr, now);
        assert_eq!(b.recv_conn_id(), 0x1001);
        assert_eq!(b.send_conn_id(), 0x1000);
        deliver(&mut b, &mut a, now, |_| false);
        assert_eq!(a.state(), State::Connected);
        (a, b, now)
    }

    #[test]
    fn the_answer_to_a_syn_connects_and_names_the_acceptors_sequence() {
        let (mut a, mut b, now) = pair();
        assert!(a.in_flight.is_empty(), "the SYN was acked");
        a.write(b"hello", now).unwrap();
        assert_eq!(deliver(&mut a, &mut b, now, |_| false), b"hello");
        b.write(b"back", now).unwrap();
        assert_eq!(deliver(&mut b, &mut a, now, |_| false), b"back", "the acceptor's first data is delivered");
    }

    #[test]
    fn received_data_is_acked() {
        let (mut a, mut b, now) = pair();
        a.write(&[7u8; 5000], now).unwrap();
        let got = deliver(&mut a, &mut b, now, |_| false);
        assert_eq!(got.len(), 5000);
        assert!(!a.in_flight.is_empty());
        deliver(&mut b, &mut a, now, |_| false);
        assert!(a.in_flight.is_empty(), "b's ack released every packet");
        assert_eq!(a.in_flight_bytes, 0);
    }

    #[test]
    fn out_of_order_packets_are_held_and_selectively_acked() {
        let (mut a, mut b, now) = pair();
        let data: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        a.write(&data, now).unwrap();
        let mut packets = a.poll(now);
        let first = packets.remove(0);
        for p in &packets {
            assert!(b.on_datagram(p, now).unwrap().is_empty(), "held behind the gap");
        }
        let ack = b.poll(now);
        let h = utp::decode(&ack[0]).unwrap();
        assert_eq!(h.sack().map(<[u16]>::len), Some(packets.len()), "the held packets are named");
        a.on_datagram(&ack[0], now).unwrap();
        assert_eq!(a.in_flight.len(), 1, "only the gap is still in flight");
        assert_eq!(b.on_datagram(&first, now).unwrap(), data, "in order once the gap fills");
    }

    #[test]
    fn a_lost_packet_is_resent_on_the_selective_ack() {
        let (mut a, mut b, now) = pair();
        // Let the window open past the four initial packets first.
        for _ in 0..20 {
            a.write(&[1u8; MAX_PAYLOAD], now).unwrap();
            deliver(&mut a, &mut b, now, |_| false);
            deliver(&mut b, &mut a, now, |_| false);
        }
        a.write(&[2u8; 6 * MAX_PAYLOAD], now).unwrap();
        let got = deliver(&mut a, &mut b, now, |i| i == 0);
        assert!(got.is_empty());
        // b's ack reports the packets past the hole; a resends it at once.
        let before = a.stats().retransmits;
        deliver(&mut b, &mut a, now, |_| false);
        assert_eq!(a.stats().retransmits, before + 1);
        let got = deliver(&mut a, &mut b, now, |_| false);
        assert_eq!(got.len(), 6 * MAX_PAYLOAD);
    }

    #[test]
    fn a_timeout_resends_the_oldest_and_shrinks_the_window() {
        let (mut a, _b, now) = pair();
        a.write(&[1u8; 3 * MAX_PAYLOAD], now).unwrap();
        let _ = a.poll(now);
        let deadline = a.next_deadline().unwrap();
        assert!(deadline > now);
        let resent = a.poll(deadline);
        assert_eq!(resent.len(), 1, "only the oldest packet");
        assert_eq!(a.stats().timeouts, 1);
        assert!(a.next_deadline().unwrap() > deadline, "the timer is re-armed, doubled");
    }

    #[test]
    fn repeated_timeouts_end_the_connection() {
        let (mut a, _b, mut now) = pair();
        a.write(b"x", now).unwrap();
        let _ = a.poll(now);
        for _ in 0..10 {
            if let Some(d) = a.next_deadline() {
                now = d;
            }
            let _ = a.poll(now);
        }
        assert_eq!(a.state(), State::Reset);
    }

    #[test]
    fn close_sends_a_fin_after_the_data_and_both_sides_finish() {
        let (mut a, mut b, now) = pair();
        a.write(b"bye", now).unwrap();
        a.close(now).unwrap();
        assert_eq!(deliver(&mut a, &mut b, now, |_| false), b"bye");
        assert!(b.peer_fin_seen(), "the stream ended at the FIN");
        b.close(now).unwrap();
        deliver(&mut b, &mut a, now, |_| false);
        assert!(a.peer_fin_seen());
        deliver(&mut a, &mut b, now, |_| false);
        assert_eq!(a.state(), State::Closed);
        assert_eq!(b.state(), State::Closed);
    }

    #[test]
    fn a_reset_ends_the_connection() {
        let (mut a, mut b, now) = pair();
        a.reset(now);
        deliver(&mut a, &mut b, now, |_| false);
        assert_eq!(b.state(), State::Reset);
        assert_eq!(b.write(b"x", now), Err(ConnError::NotOpen));
    }

    #[test]
    fn a_packet_for_another_connection_is_rejected() {
        let (_a, mut b, now) = pair();
        let mut other = Connection::connect(addr(3), 0x2000, now);
        let _ = other.poll(now);
        other.state = State::Connected;
        other.write(b"x", now).unwrap();
        let d = other.poll(now);
        assert_eq!(b.on_datagram(&d[0], now), Err(ConnError::WrongConnection));
    }

    #[test]
    fn a_repeated_syn_is_answered_again() {
        let now = Instant::now();
        let mut a = Connection::connect(addr(2), 0x1000, now);
        let syn = a.poll(now).remove(0);
        let h = utp::decode(&syn).unwrap();
        let mut b = Connection::accept(addr(1), h.connection_id, h.seq_nr, now);
        let _ = b.poll(now);
        b.on_datagram(&syn, now).unwrap();
        assert_eq!(b.poll(now).len(), 1, "the answer is sent again");
    }

    #[test]
    fn the_send_queue_is_bounded() {
        let (mut a, _b, now) = pair();
        let taken = a.write(&vec![0u8; 2 * MAX_SEND_BUFFER], now).unwrap();
        assert_eq!(taken, MAX_SEND_BUFFER);
        assert_eq!(a.write(b"more", now).unwrap(), 0);
    }

    #[test]
    fn the_window_limits_what_is_in_flight() {
        let (mut a, _b, now) = pair();
        a.write(&vec![0u8; 100 * MAX_PAYLOAD], now).unwrap();
        let sent = a.poll(now).len();
        assert!(sent <= crate::utp::INITIAL_WINDOW + 1, "{sent} packets went out at once");
    }

    #[test]
    fn a_stream_survives_a_sequence_wrap() {
        let (mut a, mut b, now) = pair();
        a.seq_nr = u16::MAX - 2;
        b.ack_nr = u16::MAX - 3;
        let data: Vec<u8> = (0..10 * MAX_PAYLOAD).map(|i| i as u8).collect();
        let mut got = Vec::new();
        let mut offset = 0;
        for _ in 0..50 {
            offset += a.write(&data[offset..], now).unwrap();
            got.extend(deliver(&mut a, &mut b, now, |_| false));
            deliver(&mut b, &mut a, now, |_| false);
        }
        assert_eq!(got, data);
    }

    #[test]
    fn sequence_order_wraps() {
        assert!(seq_lt(1, 2));
        assert!(seq_lt(u16::MAX, 0));
        assert!(!seq_lt(0, u16::MAX));
        assert!(seq_le(5, 5));
    }

    #[test]
    fn an_idle_connection_keeps_alive() {
        let (mut a, _b, now) = pair();
        let _ = a.poll(now);
        let at = a.next_deadline().unwrap();
        assert!(at >= now + KEEPALIVE - Duration::from_millis(5));
        assert_eq!(a.poll(at).len(), 1);
    }

    #[test]
    fn random_ids_are_never_zero() {
        for _ in 0..1000 {
            assert_ne!(random_conn_id(), 0);
        }
        assert_ne!(random_conn_id(), random_conn_id());
    }
}
