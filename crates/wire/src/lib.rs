//! BitTorrent peer wire protocol: framing, handshake, and message codecs
//! (FR-15, FR-21, NFR-32, AC-22).
//!
//! Every message is length-prefixed with a 4-byte big-endian header. A peer
//! that announces a length above the configured cap is dropped before its
//! body is read, so a hostile peer cannot force an unbounded allocation
//! (NFR-32).
#![forbid(unsafe_code)]

pub mod metadata;
pub mod mse;
pub mod pex;
pub mod utp;
pub mod utp_cc;
pub mod utp_conn;
pub mod utp_socket;

use std::fmt;

/// Largest accepted message body (NFR-33 default 1 MiB). Metadata messages
/// are capped separately by `MAX_MESSAGE_BYTES` plus the metadata ceiling,
/// because a `.torrent` is allowed to be larger than a control message.
pub const MAX_MESSAGE_BYTES: u32 = 1024 * 1024;
/// Absolute ceiling for any single message, including metadata (NFR-25).
pub const MAX_ABSOLUTE_BYTES: u32 = 4 * 1024 * 1024;
/// The BEP 3 handshake is 68 bytes: a 1-byte protocol-name length, the
/// 19-byte name, 8 reserved bytes, the 20-byte info hash of the torrent the
/// peer wants, and the 20-byte peer id. A BEP 10 extension handshake appends
/// 20 more bytes, making 88.
pub const HANDSHAKE_LEN: usize = 68;
/// Length of a BEP 10 extension handshake.
pub const HANDSHAKE_WITH_EXT_LEN: usize = 88;
/// Bytes of extension handshake after a base handshake.
pub const EXTENSION_LEN: usize = 20;
/// The protocol name this client speaks.
pub const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WireError {
    #[error("message length {0} exceeds the {1} byte limit")]
    TooLarge(u32, u32),
    #[error("unexpected end of stream: need {0} more bytes")]
    Truncated(usize),
    #[error("bad protocol name in handshake")]
    BadProtocol,
    #[error("the handshake names a different torrent")]
    WrongInfoHash,
    #[error("unsupported extension protocol: {0}")]
    UnsupportedExtension(u8),
    #[error("message id {0} is not recognised")]
    UnknownMessage(u8),
    #[error("malformed bitfield")]
    BadBitfield,
    #[error("invalid peer id")]
    BadPeerId,
    #[error("message declares id {0} but the body is inconsistent")]
    Inconsistent(&'static str),
}

/// The outcome of parsing one framed message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    KeepAlive,
    Choke { choked: bool },
    Interested { interested: bool },
    Have { index: u32 },
    Bitfield { bits: Vec<u8> },
    HaveAll,
    /// BEP 6: the peer holds no pieces, in place of an empty bitfield.
    HaveNone,
    /// BEP 6: the peer suggests we ask for this piece (it has it cached).
    SuggestPiece { index: u32 },
    /// BEP 6: the peer will not answer this request.
    RejectRequest { index: u32, begin: u32, length: u32 },
    /// BEP 6: this piece may be requested even while the peer chokes us.
    AllowedFast { index: u32 },
    Request { index: u32, begin: u32, length: u32 },
    Cancel { index: u32, begin: u32, length: u32 },
    Port { port: u16 },
    Piece { index: u32, begin: u32, block: Vec<u8> },
    Extended { id: u8, payload: Vec<u8> },
    /// An extended message whose sub-id this client does not implement.
    ExtendedUnknown { id: u8, payload: Vec<u8> },
    /// BEP 52: send these hashes of a file's Merkle tree.
    HashRequest(HashSpan),
    /// BEP 52: the hashes asked for, then the uncle hashes of the proof,
    /// lowest layer first.
    Hashes { span: HashSpan, hashes: Vec<[u8; 32]> },
    /// BEP 52: the request will not be answered.
    HashReject(HashSpan),
}

/// Which hashes of which file's tree a BEP 52 hash message is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HashSpan {
    /// The file's `pieces root`.
    pub root: [u8; 32],
    /// The layer the hashes are taken from, counting up from the 16 KiB
    /// blocks at 0.
    pub base_layer: u32,
    /// The first hash's index within that layer; a multiple of `length`.
    pub index: u32,
    /// How many hashes, a power of two.
    pub length: u32,
    /// How many layers of uncle hashes above them the answer carries.
    pub proof_layers: u32,
}

impl HashSpan {
    const LEN: usize = 32 + 4 * 4;

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.root);
        for n in [self.base_layer, self.index, self.length, self.proof_layers] {
            out.extend_from_slice(&n.to_be_bytes());
        }
    }

    fn read(b: &[u8]) -> Result<Self, WireError> {
        if b.len() < Self::LEN {
            return Err(WireError::Truncated(Self::LEN - b.len()));
        }
        let mut root = [0u8; 32];
        root.copy_from_slice(&b[..32]);
        let n = |at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        Ok(HashSpan { root, base_layer: n(32), index: n(36), length: n(40), proof_layers: n(44) })
    }
}

impl Message {
    /// The wire message id for this message. Keep-alive has no id and reports
    /// -1, matching the protocol's "length 0, no id" encoding.
    ///
    /// The numbering is the protocol's own (BEP 3, BEP 5, BEP 6): `request` is
    /// 6, `piece` 7, `cancel` 8, `port` 9, and the fast extension's `have all`
    /// is 14. Anything else is not understood by any other client, which is
    /// how a shift here turns into "the peer drops us" (FR-15).
    pub fn id(&self) -> u8 {
        match self {
            Message::KeepAlive => u8::MAX,
            Message::Choke { choked: true } => 0,
            Message::Choke { choked: false } => 1,
            Message::Interested { interested: true } => 2,
            Message::Interested { interested: false } => 3,
            Message::Have { .. } => 4,
            Message::Bitfield { .. } => 5,
            Message::Request { .. } => 6,
            Message::Piece { .. } => 7,
            Message::Cancel { .. } => 8,
            Message::Port { .. } => 9,
            // BEP 6's fast extension.
            Message::SuggestPiece { .. } => 13,
            Message::HaveAll => 14,
            Message::HaveNone => 15,
            Message::RejectRequest { .. } => 16,
            Message::AllowedFast { .. } => 17,
            Message::Extended { .. } | Message::ExtendedUnknown { .. } => 20,
            // BEP 52.
            Message::HashRequest(_) => 21,
            Message::Hashes { .. } => 22,
            Message::HashReject(_) => 23,
        }
    }
}

// Shorthand constructors mirroring the protocol's message names.
impl Message {
    pub fn unchoke() -> Self {
        Message::Choke { choked: false }
    }
    pub fn choke() -> Self {
        Message::Choke { choked: true }
    }
    pub fn interested() -> Self {
        Message::Interested { interested: true }
    }
    pub fn not_interested() -> Self {
        Message::Interested { interested: false }
    }
}

/// Write a framed message. Returns the encoded body without the length prefix
/// unless `include_length` is set.
pub fn encode(msg: &Message) -> Result<Vec<u8>, WireError> {
    let body = match msg {
        Message::KeepAlive => Vec::new(),
        Message::Choke { .. } | Message::Interested { .. } | Message::HaveAll | Message::HaveNone => {
            vec![msg.id()]
        }
        Message::Have { index } | Message::SuggestPiece { index } | Message::AllowedFast { index } => {
            let mut v = vec![msg.id()];
            v.extend_from_slice(&index.to_be_bytes());
            v
        }
        Message::Bitfield { bits } => {
            let mut v = vec![5u8];
            v.extend_from_slice(bits);
            v
        }
        Message::Request { index, begin, length }
        | Message::Cancel { index, begin, length }
        | Message::RejectRequest { index, begin, length } => {
            let mut v = vec![msg.id()];
            v.extend_from_slice(&index.to_be_bytes());
            v.extend_from_slice(&begin.to_be_bytes());
            v.extend_from_slice(&length.to_be_bytes());
            v
        }
        Message::Port { port } => {
            let mut v = vec![msg.id()];
            v.extend_from_slice(&port.to_be_bytes());
            v
        }
        Message::Piece { index, begin, block } => {
            let mut v = vec![msg.id()];
            v.extend_from_slice(&index.to_be_bytes());
            v.extend_from_slice(&begin.to_be_bytes());
            v.extend_from_slice(block);
            v
        }
        Message::Extended { id, payload } => {
            let mut v = vec![20u8, *id];
            v.extend_from_slice(payload);
            v
        }
        Message::ExtendedUnknown { id, payload } => {
            let mut v = vec![20u8, *id];
            v.extend_from_slice(payload);
            v
        }
        Message::HashRequest(span) | Message::HashReject(span) => {
            let mut v = vec![msg.id()];
            span.write(&mut v);
            v
        }
        Message::Hashes { span, hashes } => {
            let mut v = Vec::with_capacity(1 + HashSpan::LEN + hashes.len() * 32);
            v.push(msg.id());
            span.write(&mut v);
            for h in hashes {
                v.extend_from_slice(h);
            }
            v
        }
    };
    if body.len() as u64 > u64::from(MAX_ABSOLUTE_BYTES) {
        return Err(WireError::TooLarge(
            body.len() as u32,
            MAX_ABSOLUTE_BYTES,
        ));
    }
    Ok(body)
}

/// Encode with the 4-byte length prefix, ready to write to a socket.
pub fn encode_framed(msg: &Message) -> Result<Vec<u8>, WireError> {
    let body = encode(msg)?;
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Read the 4-byte length prefix. Returns the declared body length, rejecting
/// anything above `limit` (NFR-32, AC-22). A length of 0 is a keep-alive.
pub fn read_length(prefix: [u8; 4], limit: u32) -> Result<u32, WireError> {
    let len = u32::from_be_bytes(prefix);
    if len > limit {
        return Err(WireError::TooLarge(len, limit));
    }
    Ok(len)
}

/// Decode a message body (the bytes after the length prefix). A body of length
/// 0 is a keep-alive.
pub fn decode_body(body: &[u8]) -> Result<Message, WireError> {
    let Some(&id) = body.first() else {
        return Ok(Message::KeepAlive);
    };
    let rest = &body[1..];
    let msg = match id {
        0 => Message::choke(),
        1 => Message::unchoke(),
        2 => Message::interested(),
        3 => Message::not_interested(),
        4 => {
            let index = read_u32(rest)?;
            Message::Have { index }
        }
        5 => {
            if rest.is_empty() {
                return Err(WireError::BadBitfield);
            }
            Message::Bitfield { bits: rest.to_vec() }
        }
        6 => {
            let (index, begin, length) = read_request(rest)?;
            Message::Request { index, begin, length }
        }
        7 => {
            let index = read_u32(rest)?;
            let begin = read_u32(&rest[4..])?;
            let block = rest[8..].to_vec();
            Message::Piece { index, begin, block }
        }
        8 => {
            let (index, begin, length) = read_request(rest)?;
            Message::Cancel { index, begin, length }
        }
        9 => {
            // BEP 5's DHT port announcement: two bytes, nothing else.
            if rest.len() != 2 {
                return Err(WireError::Inconsistent("port"));
            }
            let port = u16::from_be_bytes([rest[0], rest[1]]);
            Message::Port { port }
        }
        // BEP 6 fast extension.
        13 => Message::SuggestPiece { index: read_u32(rest)? },
        14 => Message::HaveAll,
        15 => Message::HaveNone,
        16 => {
            let (index, begin, length) = read_request(rest)?;
            Message::RejectRequest { index, begin, length }
        }
        17 => Message::AllowedFast { index: read_u32(rest)? },
        20 => {
            let Some(&ext) = rest.first() else {
                return Err(WireError::Inconsistent("extended"));
            };
            let payload = rest[1..].to_vec();
            // ut_metadata (1) and ut_pex (2) are decoded by their own modules;
            // the raw payload is passed through here.
            Message::ExtendedUnknown { id: ext, payload }
        }
        // BEP 52's hash messages.
        21 | 23 => {
            if rest.len() != HashSpan::LEN {
                return Err(WireError::Inconsistent("hash request"));
            }
            let span = HashSpan::read(rest)?;
            if id == 21 { Message::HashRequest(span) } else { Message::HashReject(span) }
        }
        22 => {
            let span = HashSpan::read(rest)?;
            let tail = &rest[HashSpan::LEN..];
            if !tail.len().is_multiple_of(32) {
                return Err(WireError::Inconsistent("hashes"));
            }
            let (hashes, _) = tail.as_chunks::<32>();
            Message::Hashes { span, hashes: hashes.to_vec() }
        }
        other => return Err(WireError::UnknownMessage(other)),
    };
    Ok(msg)
}

fn read_u32(b: &[u8]) -> Result<u32, WireError> {
    if b.len() < 4 {
        return Err(WireError::Truncated(4 - b.len().min(4)));
    }
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_request(b: &[u8]) -> Result<(u32, u32, u32), WireError> {
    if b.len() < 12 {
        return Err(WireError::Truncated(12 - b.len()));
    }
    Ok((
        u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
    ))
}

// ---- handshake ---------------------------------------------------------

/// A parsed peer handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    /// The torrent the peer wants. A connection is only meaningful for the
    /// torrent it names (BEP 3), which is what lets one listening socket serve
    /// every torrent in a session.
    pub info_hash: [u8; 20],
    pub reserved: [u8; 8],
    pub peer_id: [u8; 20],
    /// The 20-byte extension handshake, if the peer sent one.
    pub extensions: Option<[u8; 20]>,
}

/// Build the 68-byte handshake this client sends (BEP 3, FR-15).
pub fn build_handshake(info_hash: [u8; 20], reserved: [u8; 8], peer_id: [u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HANDSHAKE_LEN);
    out.push(PROTOCOL.len() as u8);
    out.extend_from_slice(PROTOCOL);
    out.extend_from_slice(&reserved);
    out.extend_from_slice(&info_hash);
    out.extend_from_slice(&peer_id);
    out
}

/// The reserved bytes this client sends: the extension protocol bit
/// (BEP 10), which is what makes a peer send its extension handshake (and
/// without it no peer answers `ut_metadata`, FR-21), and the fast extension
/// bit (BEP 6) when that is on.
///
/// The listen port is not here: it goes in the extension handshake's `p`.
/// It used to fill the last two reserved bytes, which are flags, so the
/// port number switched other extensions on and off.
pub fn local_reserved(fast: bool) -> [u8; 8] {
    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10;
    if fast {
        reserved[7] |= FAST_EXTENSION_BIT;
    }
    reserved
}

/// The fast extension's bit in the last reserved byte (BEP 6).
pub const FAST_EXTENSION_BIT: u8 = 0x04;

/// BEP 52's bit in the last reserved byte: this side speaks v2 for the
/// torrent the handshake names.
pub const V2_BIT: u8 = 0x10;

/// [`local_reserved`], with BEP 52's v2 bit set when `v2` is.
pub fn local_reserved_for(fast: bool, v2: bool) -> [u8; 8] {
    let mut reserved = local_reserved(fast);
    if v2 {
        reserved[7] |= V2_BIT;
    }
    reserved
}

/// Whether reserved bytes say the fast extension is supported.
pub fn supports_fast(reserved: &[u8; 8]) -> bool {
    reserved[7] & FAST_EXTENSION_BIT != 0
}

/// Build the handshake this client sends (see [`local_reserved`]).
pub fn build_local_handshake(info_hash: [u8; 20], peer_id: [u8; 20], fast: bool) -> Vec<u8> {
    build_handshake(info_hash, local_reserved(fast), peer_id)
}

/// How many pieces a peer is allowed to fetch while choked (BEP 6's `k`).
pub const ALLOWED_FAST_COUNT: usize = 10;

/// BEP 6's canonical allowed-fast set for an IPv4 peer: up to `k` piece
/// indices from SHA-1 over the peer's /24 network and the info hash. Both
/// sides compute the same set, which is what stops a peer collecting more
/// by reconnecting. Empty for a torrent with no pieces.
pub fn allowed_fast_set(k: usize, ip: std::net::Ipv4Addr, info_hash: &[u8; 20], piece_count: u32) -> Vec<u32> {
    let mut set = Vec::with_capacity(k);
    if piece_count == 0 {
        return set;
    }
    let k = k.min(piece_count as usize);
    let mut x = Vec::with_capacity(24);
    x.extend_from_slice(&(u32::from(ip) & 0xFFFF_FF00).to_be_bytes());
    x.extend_from_slice(info_hash);
    while set.len() < k {
        let digest = underpass_hash::hash_piece_v1(&x);
        for chunk in digest.as_chunks::<4>().0 {
            if set.len() >= k {
                break;
            }
            let y = u32::from_be_bytes(*chunk);
            let index = y % piece_count;
            if !set.contains(&index) {
                set.push(index);
            }
        }
        x = digest.to_vec();
    }
    set
}

/// Parse a handshake. A 48-byte body is a base handshake; 68 bytes is a BEP
/// 10 extension handshake. Any other length is rejected, so a peer cannot
/// smuggle extra state or force an unbounded read (NFR-32).
pub fn parse_handshake(buf: &[u8]) -> Result<Handshake, WireError> {
    if buf.len() < HANDSHAKE_LEN {
        return Err(WireError::Truncated(HANDSHAKE_LEN - buf.len()));
    }
    let name_len = buf[0] as usize;
    if name_len != PROTOCOL.len() || buf[1..1 + name_len] != PROTOCOL[..] {
        return Err(WireError::BadProtocol);
    }
    let mut reserved = [0u8; 8];
    reserved.copy_from_slice(&buf[20..28]);
    let mut info_hash = [0u8; 20];
    info_hash.copy_from_slice(&buf[28..48]);
    let mut peer_id = [0u8; 20];
    peer_id.copy_from_slice(&buf[48..68]);

    let extensions = match buf.len() {
        HANDSHAKE_LEN => None,
        n if n == HANDSHAKE_WITH_EXT_LEN => {
            let mut e = [0u8; EXTENSION_LEN];
            e.copy_from_slice(&buf[HANDSHAKE_LEN..HANDSHAKE_WITH_EXT_LEN]);
            Some(e)
        }
        // Too long: a handshake is at most the extension form.
        n => return Err(WireError::TooLarge(n as u32, HANDSHAKE_WITH_EXT_LEN as u32)),
    };
    Ok(Handshake {
        info_hash,
        reserved,
        peer_id,
        extensions,
    })
}

/// Build a bitfield byte vector marking the given piece indices.
pub fn bitfield(piece_count: u32, have: impl Fn(u32) -> bool) -> Vec<u8> {
    let len = (piece_count as usize).div_ceil(8);
    let mut bits = vec![0u8; len];
    for i in 0..piece_count {
        if have(i) {
            bits[(i / 8) as usize] |= 0x80 >> (i % 8);
        }
    }
    // Trailing bits beyond piece_count must be zero.
    let extra = len * 8 - piece_count as usize;
    if extra > 0 {
        let last = bits.len() - 1;
        bits[last] &= 0xffu8 << extra;
    }
    bits
}

/// Whether piece `index` is set in a bitfield of `piece_count` pieces.
pub fn bitfield_has(bits: &[u8], piece_count: u32, index: u32) -> bool {
    if index >= piece_count {
        return false;
    }
    let byte = (index / 8) as usize;
    if byte >= bits.len() {
        return false;
    }
    bits[byte] & (0x80 >> (index % 8)) != 0
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Message::KeepAlive => write!(f, "keep-alive"),
            Message::Choke { choked: true } => write!(f, "choke"),
            Message::Choke { choked: false } => write!(f, "unchoke"),
            Message::Interested { interested: true } => write!(f, "interested"),
            Message::Interested { interested: false } => write!(f, "not-interested"),
            Message::Have { index } => write!(f, "have {index}"),
            Message::Bitfield { .. } => write!(f, "bitfield"),
            Message::HaveAll => write!(f, "have all"),
            Message::HaveNone => write!(f, "have none"),
            Message::SuggestPiece { index } => write!(f, "suggest {index}"),
            Message::AllowedFast { index } => write!(f, "allowed fast {index}"),
            Message::RejectRequest { index, begin, length } => {
                write!(f, "reject {index} {begin} {length}")
            }
            Message::Request { index, begin, length } => {
                write!(f, "request {index} {begin} {length}")
            }
            Message::Cancel { index, begin, length } => {
                write!(f, "cancel {index} {begin} {length}")
            }
            Message::Port { port } => write!(f, "port {port}"),
            Message::Piece { index, begin, block } => {
                write!(f, "piece {index} {begin} ({} bytes)", block.len())
            }
            Message::Extended { id, .. } | Message::ExtendedUnknown { id, .. } => {
                write!(f, "extended {id}")
            }
            Message::HashRequest(s) => write!(f, "hash request {}+{} layer {}", s.index, s.length, s.base_layer),
            Message::Hashes { span: s, hashes } => {
                write!(f, "hashes {}+{} layer {} ({} hashes)", s.index, s.length, s.base_layer, hashes.len())
            }
            Message::HashReject(s) => write!(f, "hash reject {}+{} layer {}", s.index, s.length, s.base_layer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bep_52_hash_messages_round_trip() {
        let span = HashSpan { root: [7; 32], base_layer: 2, index: 512, length: 512, proof_layers: 3 };
        for msg in [
            Message::HashRequest(span),
            Message::HashReject(span),
            Message::Hashes { span, hashes: vec![[1; 32], [2; 32], [3; 32]] },
        ] {
            let body = encode(&msg).unwrap();
            assert_eq!(body[0], msg.id());
            assert_eq!(decode_body(&body).unwrap(), msg);
        }
        // The header is exactly 48 bytes (BEP 52): request ids 21 and 23
        // carry nothing else, and hashes come in whole 32-byte units.
        assert_eq!(encode(&Message::HashRequest(span)).unwrap().len(), 1 + 48);
        let mut long = encode(&Message::HashRequest(span)).unwrap();
        long.push(0);
        assert!(decode_body(&long).is_err());
        let mut ragged = encode(&Message::Hashes { span, hashes: vec![[1; 32]] }).unwrap();
        ragged.pop();
        assert!(decode_body(&ragged).is_err());
        assert!(decode_body(&[21, 0, 0]).is_err());
    }

    #[test]
    fn a_v2_torrent_sets_bep_52s_bit_and_nothing_else_changes() {
        assert_eq!(local_reserved_for(true, false), local_reserved(true));
        let v2 = local_reserved_for(true, true);
        assert_eq!(v2[7], FAST_EXTENSION_BIT | V2_BIT);
        assert_eq!(v2[..7], local_reserved(true)[..7]);
    }

    #[test]
    fn the_fast_extension_messages_round_trip_with_their_ids() {
        for (msg, id) in [
            (Message::SuggestPiece { index: 7 }, 13),
            (Message::HaveNone, 15),
            (Message::RejectRequest { index: 1, begin: 16384, length: 16384 }, 16),
            (Message::AllowedFast { index: 9 }, 17),
        ] {
            let body = encode(&msg).unwrap();
            assert_eq!(body[0], id);
            assert_eq!(decode_body(&body).unwrap(), msg);
        }
    }

    #[test]
    fn the_handshake_sets_flags_only() {
        assert_eq!(local_reserved(false), [0, 0, 0, 0, 0, 0x10, 0, 0]);
        assert_eq!(local_reserved(true), [0, 0, 0, 0, 0, 0x10, 0, 0x04]);
        assert!(supports_fast(&local_reserved(true)));
        assert!(!supports_fast(&local_reserved(false)));
        let hs = parse_handshake(&build_local_handshake([1; 20], [2; 20], true)).unwrap();
        assert_eq!(hs.reserved, local_reserved(true));
    }

    #[test]
    fn the_allowed_fast_set_matches_bep_6() {
        // The example in BEP 6.
        let ip = std::net::Ipv4Addr::new(80, 4, 4, 200);
        assert_eq!(
            allowed_fast_set(7, ip, &[0xaa; 20], 1313),
            [1059, 431, 808, 1217, 287, 376, 1188]
        );
        assert_eq!(
            allowed_fast_set(9, ip, &[0xaa; 20], 1313),
            [1059, 431, 808, 1217, 287, 376, 1188, 353, 508]
        );
        assert_eq!(allowed_fast_set(10, ip, &[0xaa; 20], 3).len(), 3, "never more than the pieces");
        assert!(allowed_fast_set(10, ip, &[0xaa; 20], 0).is_empty());
    }

    fn round_trip(msg: &Message) {
        let encoded = encode(msg).unwrap();
        let decoded = decode_body(&encoded).unwrap();
        assert_eq!(&decoded, msg, "round trip changed the message");
    }

    #[test]
    fn round_trips_control_messages() {
        round_trip(&Message::KeepAlive);
        round_trip(&Message::choke());
        round_trip(&Message::unchoke());
        round_trip(&Message::interested());
        round_trip(&Message::not_interested());
        round_trip(&Message::HaveAll);
    }

    #[test]
    fn round_trips_data_messages() {
        round_trip(&Message::Have { index: 12345 });
        round_trip(&Message::Request {
            index: 7,
            begin: 16384,
            length: 16384,
        });
        round_trip(&Message::Cancel {
            index: 7,
            begin: 0,
            length: 16384,
        });
        round_trip(&Message::Port { port: 6881 });
        round_trip(&Message::Piece {
            index: 3,
            begin: 0,
            block: vec![0xAB; 256],
        });
    }

    #[test]
    fn zero_length_body_is_keep_alive() {
        assert_eq!(decode_body(&[]).unwrap(), Message::KeepAlive);
        // Framed keep-alive is a zero length prefix.
        assert_eq!(encode_framed(&Message::KeepAlive).unwrap(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn rejects_oversized_length_prefix() {
        // NFR-32 / AC-22: an oversized prefix is refused at the length, before
        // any body is read.
        let huge = (MAX_MESSAGE_BYTES + 1).to_be_bytes();
        assert_eq!(
            read_length(huge, MAX_MESSAGE_BYTES),
            Err(WireError::TooLarge(MAX_MESSAGE_BYTES + 1, MAX_MESSAGE_BYTES))
        );
        // A hostile peer sending u32::MAX must be rejected, never allocated.
        assert!(read_length(u32::MAX.to_be_bytes(), MAX_MESSAGE_BYTES).is_err());
    }

    #[test]
    fn accepts_length_at_the_limit() {
        assert_eq!(
            read_length(MAX_MESSAGE_BYTES.to_be_bytes(), MAX_MESSAGE_BYTES).unwrap(),
            MAX_MESSAGE_BYTES
        );
    }

    #[test]
    fn message_ids_are_the_protocols_own() {
        // A shift here is invisible between two copies of this client and fatal
        // against every other one: a real peer's two-byte `port` message
        // (id 9) was decoded as a `cancel` that needs twelve bytes.
        assert_eq!(Message::choke().id(), 0);
        assert_eq!(Message::unchoke().id(), 1);
        assert_eq!(Message::interested().id(), 2);
        assert_eq!(Message::not_interested().id(), 3);
        assert_eq!(Message::Have { index: 0 }.id(), 4);
        assert_eq!(Message::Bitfield { bits: vec![0] }.id(), 5);
        assert_eq!(Message::Request { index: 1, begin: 2, length: 3 }.id(), 6);
        assert_eq!(Message::Piece { index: 1, begin: 2, block: vec![9] }.id(), 7);
        assert_eq!(Message::Cancel { index: 1, begin: 2, length: 3 }.id(), 8);
        assert_eq!(Message::Port { port: 6881 }.id(), 9);
        assert_eq!(Message::HaveAll.id(), 14);
        assert_eq!(Message::Extended { id: 0, payload: vec![] }.id(), 20);

        // The wire agrees: a port message is three body bytes, id 9 first.
        let framed = encode_framed(&Message::Port { port: 6881 }).unwrap();
        assert_eq!(framed, vec![0, 0, 0, 3, 9, 0x1A, 0xE1]);
        assert_eq!(
            decode_body(&[9, 0x1A, 0xE1]).unwrap(),
            Message::Port { port: 6881 },
            "a peer's port message is not a cancel"
        );
    }

    #[test]
    fn rejects_malformed_bodies() {
        assert!(matches!(
            decode_body(&[4, 0, 0]),
            Err(WireError::Truncated(_))
        ));
        assert!(matches!(
            decode_body(&[7, 0, 0, 0, 0]),
            Err(WireError::Truncated(_))
        ));
        assert!(matches!(decode_body(&[5]), Err(WireError::BadBitfield)));
        assert!(matches!(decode_body(&[99]), Err(WireError::UnknownMessage(99))));
        assert!(matches!(decode_body(&[20]), Err(WireError::Inconsistent("extended"))));
    }

    #[test]
    fn bitfield_set_and_probe() {
        let count = 20u32;
        let bits = bitfield(count, |i| i == 0 || i == 7 || i == 19);
        assert_eq!(bits.len(), 3);
        assert!(bitfield_has(&bits, count, 0));
        assert!(!bitfield_has(&bits, count, 1));
        assert!(bitfield_has(&bits, count, 7));
        assert!(bitfield_has(&bits, count, 19));
        assert!(!bitfield_has(&bits, count, 20), "out of range is not set");
    }

    #[test]
    fn bitfield_trailing_bits_are_zero() {
        // 10 pieces needs 2 bytes. Bits 10..15 are the low 6 bits of byte 1 and
        // must be zero, so byte 1 keeps only the top 2 bits: 0b1100_0000.
        let bits = bitfield(10, |_| true);
        assert_eq!(bits, vec![0xff, 0b1100_0000]);
        assert!(!bitfield_has(&bits, 10, 10), "out-of-range bit is clear");
    }

    #[test]
    fn handshake_round_trips() {
        let reserved = [0u8; 8];
        let info_hash = [0x11u8; 20];
        let peer_id = [0x42u8; 20];
        let raw = build_handshake(info_hash, reserved, peer_id);
        assert_eq!(raw.len(), HANDSHAKE_LEN);
        let parsed = parse_handshake(&raw).unwrap();
        assert_eq!(parsed.info_hash, info_hash);
        assert_eq!(parsed.peer_id, peer_id);
        assert_eq!(parsed.reserved, reserved);
        assert!(parsed.extensions.is_none());
    }

    #[test]
    fn the_handshake_fields_sit_where_bep3_puts_them() {
        // A peer that reads the layout by the book must find the torrent it
        // asked for at bytes 28..48 and the peer id at 48..68.
        let raw = build_handshake([0xAB; 20], [0u8; 8], [0xCD; 20]);
        assert_eq!(&raw[..20], b"\x13BitTorrent protocol");
        assert_eq!(&raw[28..48], &[0xAB; 20], "info hash");
        assert_eq!(&raw[48..68], &[0xCD; 20], "peer id");
    }

    #[test]
    fn handshake_with_extensions() {
        let mut raw = build_handshake([0u8; 20], [0u8; 8], [1u8; 20]);
        raw.extend_from_slice(&[0u8; EXTENSION_LEN]);
        assert_eq!(raw.len(), HANDSHAKE_WITH_EXT_LEN);
        let parsed = parse_handshake(&raw).unwrap();
        assert_eq!(parsed.extensions, Some([0u8; EXTENSION_LEN]));
    }

    #[test]
    fn rejects_oversized_handshake() {
        let mut raw = build_handshake([0u8; 20], [0u8; 8], [0u8; 20]);
        raw.extend_from_slice(&[0u8; 64]);
        assert!(parse_handshake(&raw).is_err(), "extra trailing bytes refused");
    }

    #[test]
    fn rejects_bad_handshakes() {
        assert!(matches!(parse_handshake(&[0u8; 10]), Err(WireError::Truncated(_))));
        // Wrong protocol name.
        let mut raw = build_handshake([0u8; 20], [0u8; 8], [0u8; 20]);
        raw[0] = 19;
        raw[1] = b'X';
        assert_eq!(parse_handshake(&raw).unwrap_err(), WireError::BadProtocol);
    }

    #[test]
    fn extended_passes_payload_through() {
        // ut_metadata (id 1) and ut_pex (id 2) are handled by their modules;
        // the wire layer only guarantees the envelope.
        let msg = Message::ExtendedUnknown {
            id: 2,
            payload: vec![1, 2, 3],
        };
        round_trip(&msg);
    }
}





