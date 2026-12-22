//! Mutated peer-wire frames never panic a decoder (NFR-25).
//!
//! Every message this client speaks, encoded, then put through a seeded loop
//! of byte flips, truncations, inserted and removed spans and edited length
//! fields, and handed to the decoder a peer's bytes reach.

use underpass_core::PeerAddr;
use underpass_wire::{decode_body, encode_framed, metadata, parse_handshake, pex, read_length, utp, Message};

/// Where the length fields of an input are, as byte ranges.
type LengthFields = dyn Fn(&[u8]) -> Vec<(usize, usize)>;

/// A seeded mutator: xorshift64, so a failure names the seed that made it.
struct Mutator(u64);

impl Mutator {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    /// Apply one to four edits: byte flips and overwrites, truncation,
    /// inserted and removed spans, and edited length fields.
    fn mutate(&mut self, seed: &[u8], length_at: &LengthFields) -> Vec<u8> {
        let mut data = seed.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(7) {
                0 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] ^= 1 << self.below(8);
                }
                1 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] = [0, 0xFF, 0x7F, 0x80, b':', b'e', b'i', b'0'][self.below(8)];
                }
                2 => {
                    let at = self.below(data.len() + 1);
                    data.truncate(at);
                }
                3 => {
                    let at = self.below(data.len() + 1);
                    let n = 1 + self.below(16);
                    let byte = self.next() as u8;
                    data.splice(at..at, std::iter::repeat_n(byte, n));
                }
                4 if !data.is_empty() => {
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(32)).min(data.len());
                    data.drain(at..end);
                }
                _ => {
                    let fields = length_at(&data);
                    if fields.is_empty() {
                        continue;
                    }
                    let (start, end) = fields[self.below(fields.len())];
                    let value = self.length_value(&data[start..end]);
                    data.splice(start..end, value);
                }
            }
        }
        data
    }

    /// A new big-endian four-byte length: zero, one off, or huge.
    fn length_value(&mut self, old: &[u8]) -> Vec<u8> {
        let old = u32::from_be_bytes(old.try_into().unwrap_or([0; 4]));
        let new = match self.below(5) {
            0 => 0,
            1 => old.wrapping_add(1),
            2 => old.wrapping_sub(1),
            3 => u32::MAX,
            _ => self.next() as u32,
        };
        new.to_be_bytes().to_vec()
    }
}

/// The four-byte length prefix at the front of a frame.
fn frame_length(data: &[u8]) -> Vec<(usize, usize)> {
    if data.len() >= 4 { vec![(0, 4)] } else { Vec::new() }
}

fn span() -> underpass_wire::HashSpan {
    underpass_wire::HashSpan { root: [9; 32], base_layer: 2, index: 4, length: 4, proof_layers: 1 }
}

fn frames() -> Vec<(&'static str, Vec<u8>)> {
    let messages = [
        ("keep-alive", Message::KeepAlive),
        ("choke", Message::Choke { choked: true }),
        ("interested", Message::Interested { interested: true }),
        ("have", Message::Have { index: 7 }),
        ("bitfield", Message::Bitfield { bits: vec![0xFF, 0x0F, 0x80] }),
        ("have all", Message::HaveAll),
        ("have none", Message::HaveNone),
        ("suggest", Message::SuggestPiece { index: 3 }),
        ("reject", Message::RejectRequest { index: 1, begin: 16384, length: 16384 }),
        ("allowed fast", Message::AllowedFast { index: 9 }),
        ("request", Message::Request { index: 1, begin: 0, length: 16384 }),
        ("cancel", Message::Cancel { index: 1, begin: 0, length: 16384 }),
        ("port", Message::Port { port: 6881 }),
        ("piece", Message::Piece { index: 2, begin: 0, block: vec![0xAB; 64] }),
        ("hash request", Message::HashRequest(span())),
        ("hashes", Message::Hashes { span: span(), hashes: vec![[3; 32]; 4] }),
        ("hash reject", Message::HashReject(span())),
        ("extended", Message::Extended { id: 0, payload: metadata::encode_handshake_full(Some(30_000), true, Some(6881)) }),
    ];
    messages
        .into_iter()
        .map(|(name, message)| (name, encode_framed(&message).expect("the message encodes")))
        .collect()
}

/// Decode a frame the way a connection does: the prefix, then the body.
fn decode_frame(input: &[u8]) {
    if input.len() < 4 {
        return;
    }
    let prefix = [input[0], input[1], input[2], input[3]];
    if let Ok(length) = read_length(prefix, 1 << 20) {
        let body = &input[4..];
        let _ = decode_body(&body[..(length as usize).min(body.len())]);
    }
    let _ = decode_body(&input[4..]);
}

fn run(name: &str, seed: &[u8], salt: u64, length_at: &LengthFields, decode: &dyn Fn(&[u8])) {
    let mut m = Mutator(0x9E37_79B9_7F4A_7C15 ^ salt);
    for round in 0..5_000 {
        let input = m.mutate(seed, length_at);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decode(&input)));
        assert!(outcome.is_ok(), "{name}: round {round} panicked on {input:02x?}");
    }
}

#[test]
fn mutated_peer_messages_never_panic_the_decoder() {
    for (salt, (name, frame)) in frames().into_iter().enumerate() {
        run(name, &frame, salt as u64 + 1, &frame_length, &decode_frame);
    }
}

#[test]
fn a_mutated_handshake_never_panics() {
    let handshake = underpass_wire::build_handshake([0x11; 20], [0, 0, 0, 0, 0, 0x10, 0, 0x05], *b"-UP0100-abcdefghijkl");
    run("handshake", &handshake, 101, &|_| Vec::new(), &|input| {
        let _ = parse_handshake(input);
    });
}

#[test]
fn mutated_extension_payloads_never_panic() {
    let peers = [PeerAddr::new([1, 2, 3, 4].into(), 6881), PeerAddr::new([5, 6, 7, 8].into(), 51413)];
    let payloads = [
        ("metadata handshake", metadata::encode_handshake_full(Some(30_000), true, Some(6881))),
        ("metadata request", metadata::encode_request(1)),
        ("metadata data", metadata::encode_data(0, 20_000, &[0x42; 300])),
        ("metadata reject", metadata::encode_reject(2)),
        ("pex added", pex::encode_added(&peers)),
        ("pex dropped", pex::encode_dropped(&peers)),
    ];
    for (salt, (name, payload)) in payloads.into_iter().enumerate() {
        run(name, &payload, 200 + salt as u64, &|_| Vec::new(), &|input| {
            let _ = metadata::decode(input);
            let _ = metadata::decode_handshake(input);
            let _ = metadata::decode_listen_port(input);
            let _ = metadata::info_dict_range(input);
            let _ = pex::decode(input);
            let _ = pex::handshake_id(input);
        });
    }
}

#[test]
fn mutated_utp_packets_never_panic() {
    let mut header = utp::Header::new(utp::PacketType::State, 4321);
    header.seq_nr = 100;
    header.ack_nr = 90;
    header.extensions = vec![utp::Extension::Sack(vec![92, 95, 100])];
    let mut packet = header.encode();
    packet.extend_from_slice(b"payload");
    run("utp", &packet, 300, &|_| Vec::new(), &|input| {
        if let Ok(h) = utp::decode(input) {
            let _ = h.encoded_len();
        }
    });
}

#[test]
fn a_connection_fed_mutated_packets_never_panics() {
    // The state machine, not only the header decoder: data, acks with
    // selective acks, a FIN and a reset, each mutated, fed in sequence to
    // one accepted connection that keeps polling (PLAN-safety.md S7).
    use std::time::{Duration, Instant};
    use underpass_wire::utp_conn::Connection;
    let peer: std::net::SocketAddr = "81.2.3.4:6881".parse().unwrap();
    let start = Instant::now();
    let mut conn = Connection::accept(peer, 1000, 500, start);
    let first = conn.poll(start);
    let ours = first.first().and_then(|p| utp::decode(p).ok()).map_or(0, |h| h.seq_nr);
    let packet = |kind, seq: u16, ack: u16, sack: bool, payload: &[u8]| {
        let mut h = utp::Header::new(kind, 1001);
        h.seq_nr = seq;
        h.ack_nr = ack;
        if sack {
            h.extensions = vec![utp::Extension::Sack(vec![ack.wrapping_add(2), ack.wrapping_add(5)])];
        }
        let mut out = h.encode();
        out.extend_from_slice(payload);
        out
    };
    let seeds = [
        packet(utp::PacketType::Data, 501, ours, false, b"hello"),
        packet(utp::PacketType::Data, 503, ours, true, &[7; 300]),
        packet(utp::PacketType::State, 501, ours, true, b""),
        packet(utp::PacketType::Fin, 504, ours, false, b""),
        packet(utp::PacketType::Reset, 504, ours, false, b""),
    ];
    let mut m = Mutator(0xA5A5_5A5A_1234_8765);
    let mut now = start;
    for round in 0..20_000 {
        let seed = &seeds[m.below(seeds.len())];
        let input = m.mutate(seed, &|_| Vec::new());
        now += Duration::from_millis(m.below(50) as u64);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = conn.on_datagram(&input, now);
            let _ = conn.poll(now);
        }));
        assert!(outcome.is_ok(), "round {round} panicked on {input:02x?}");
        if round % 2000 == 1999 {
            // A reset or FIN ends it; start a fresh one so the rest still
            // reaches a live connection.
            conn = Connection::accept(peer, 1000, 500, now);
            let _ = conn.poll(now);
        }
    }
}

#[test]
fn a_hostile_encryption_key_never_panics() {
    // The peer's Diffie-Hellman public key is the first thing it sends
    // under encryption (MSE), before any check of who it is.
    let ours = underpass_wire::mse::KeyExchange::new();
    let seed = underpass_wire::mse::KeyExchange::new().public().to_vec();
    run("mse key", &seed, 400, &|_| Vec::new(), &|input| {
        let _ = ours.secret(input);
    });
    for edge in [vec![0u8; 96], vec![0xFF; 96], { let mut one = vec![0u8; 96]; one[95] = 1; one }] {
        assert!(ours.secret(&edge).is_none(), "a degenerate key is refused");
    }
}
