//! The `ut_metadata` extension (BEP 9), which is how a magnet link gets its
//! `.torrent` (FR-21, FR-2).
//!
//! A peer advertises the extension in the 20 bytes that follow the handshake
//! (BEP 10), then exchanges bencoded messages whose first byte is the
//! sub-message type:
//!
//! | type | name      | arguments                          |
//! |------|-----------|------------------------------------|
//! | 0    | request   | `piece`, `total_size`              |
//! | 1    | data      | `piece`, `total_size`, `data`      |
//! | 2    | reject    | `piece`                           |
//!
//! Metadata is transferred as 16 KiB pieces, like data pieces, and the last
//! piece is short. That means the protocol's own `Request` message works
//! unchanged, which is why the download pipeline in `underpass-engine` needed no
//! special case for metadata (D-3).

use underpass_core::bencode::{self, Dict, Value};
use underpass_core::torrent::parse_torrent;

use crate::pex::UT_PEX_ID;

/// The extension's id on the wire (BEP 10 assigns it 1).
pub const UT_METADATA_ID: u8 = 1;
/// Metadata pieces are 16 KiB, the BEP 9 size.
pub const METADATA_PIECE_SIZE: usize = 16 * 1024;
/// The largest `.torrent` this client will accept (FR-21, NFR-25). The parser
/// has the same ceiling, so the two agree.
pub const MAX_METADATA_SIZE: usize = 1024 * 1024;

/// The sub-message type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    Request,
    Data,
    Reject,
    /// An extension sub-message this client does not implement.
    Unknown(u8),
}

impl MessageType {
    pub fn as_u8(self) -> u8 {
        match self {
            MessageType::Request => 0,
            MessageType::Data => 1,
            MessageType::Reject => 2,
            MessageType::Unknown(v) => v,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MetadataError {
    #[error("malformed metadata message: {0}")]
    Bencode(#[from] bencode::Error),
    #[error("unknown metadata sub-message {0}")]
    UnknownType(u8),
    #[error("piece index {0} is out of range for {1} piece(s)")]
    BadPiece(u32, u32),
    #[error("total size {0} is outside the accepted range")]
    BadSize(i64),
    #[error("the metadata claims to be {claimed} bytes, which exceeds the {max} byte limit")]
    TooLarge { claimed: i64, max: usize },
    #[error("a data message is missing its payload")]
    MissingData,
    #[error("a data message is shorter than the piece it claims to carry")]
    ShortPiece,
}

/// A decoded `ut_metadata` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Ask a peer for a metadata piece. A request carries nothing else: the
    /// size of the metadata comes from the extension handshake (BEP 9).
    Request { piece: u32 },
    /// A piece of metadata. `data` is at most 16 KiB.
    Data {
        piece: u32,
        total_size: u32,
        data: Vec<u8>,
    },
    /// The peer will not send that piece.
    Reject { piece: u32 },
}

/// How many 16 KiB pieces a metadata blob of `total_size` bytes has.
pub fn piece_count(total_size: u32) -> u32 {
    (total_size as usize).div_ceil(METADATA_PIECE_SIZE) as u32
}

/// The byte range of metadata `piece` within a blob of `total_size` bytes.
pub fn piece_range(total_size: u32, piece: u32) -> Option<(usize, usize)> {
    let start = piece as usize * METADATA_PIECE_SIZE;
    if start >= total_size as usize {
        return None;
    }
    let end = (start + METADATA_PIECE_SIZE).min(total_size as usize);
    Some((start, end))
}

/// Decode a `ut_metadata` payload.
///
/// The payload *is* the bencoded dictionary, with the message type as its
/// `msg_type` key (BEP 9) — a data message appends the piece's bytes after the
/// dictionary rather than wrapping them in it.
pub fn decode(payload: &[u8]) -> Result<Message, MetadataError> {
    // The dictionary's end has to be found by scanning: a re-encode is not
    // safe, because bencode has more than one valid encoding of a value.
    let Some(dict_len) = bencode_dict_len(payload) else {
        return Err(MetadataError::Bencode(bencode::Error::UnexpectedEof(0)));
    };
    let d = bencode::decode_dict(&payload[..dict_len])?;
    let kind = d
        .int("msg_type")
        .ok_or(MetadataError::UnknownType(0))?;
    let piece = read_piece(&d)?;
    // An unrecognised type is reported as such, so a peer sending a future
    // extension is ignored rather than mis-reported (BEP 9).
    if kind != i64::from(MessageType::Request.as_u8())
        && kind != i64::from(MessageType::Data.as_u8())
        && kind != i64::from(MessageType::Reject.as_u8())
    {
        return Err(MetadataError::UnknownType(kind as u8));
    }
    if kind == i64::from(MessageType::Data.as_u8()) {
        let total_size = read_total_size(&d)?;
        // Everything after the dictionary is the metadata piece.
        let data = payload
            .get(dict_len..)
            .ok_or(MetadataError::MissingData)?
            .to_vec();
        if data.len() > METADATA_PIECE_SIZE {
            return Err(MetadataError::TooLarge {
                claimed: data.len() as i64,
                max: METADATA_PIECE_SIZE,
            });
        }
        return Ok(Message::Data {
            piece,
            total_size,
            data,
        });
    }
    if kind == i64::from(MessageType::Request.as_u8()) {
        return Ok(Message::Request { piece });
    }
    Ok(Message::Reject { piece })
}

/// The length in bytes of the bencode dictionary that starts `body`.
///
/// This scans the structure rather than decoding and re-encoding, because
/// bencode can encode the same value more than one way and a re-encode would
/// report the wrong length.
fn bencode_dict_len(body: &[u8]) -> Option<usize> {
    fn scan(body: &[u8], pos: usize) -> Option<usize> {
        let b = *body.get(pos)?;
        match b {
            b'i' => {
                let end = body[pos..].iter().position(|c| *c == b'e')?;
                Some(pos + end + 1)
            }
            b'l' | b'd' => {
                let mut p = pos + 1;
                loop {
                    let c = *body.get(p)?;
                    if c == b'e' {
                        return Some(p + 1);
                    }
                    if c == b'l' || c == b'd' {
                        p = scan(body, p)?;
                        continue;
                    }
                    // A key or element: a length-prefixed string, or an
                    // integer.
                    if c.is_ascii_digit() {
                        let colon = body[p..].iter().position(|c| *c == b':')?;
                        let len: usize = std::str::from_utf8(&body[p..p + colon]).ok()?.parse().ok()?;
                        p = p + colon + 1 + len;
                        continue;
                    }
                    if c == b'i' {
                        p = scan(body, p)?;
                        continue;
                    }
                    return None;
                }
            }
            b'0'..=b'9' => {
                let colon = body[pos..].iter().position(|c| *c == b':')?;
                let len: usize = std::str::from_utf8(&body[pos..pos + colon]).ok()?.parse().ok()?;
                Some(pos + colon + 1 + len)
            }
            _ => None,
        }
    }
    if body.first() != Some(&b'd') {
        return None;
    }
    scan(body, 0)
}

fn read_piece(d: &Dict<'_>) -> Result<u32, MetadataError> {
    let piece = d
        .int("piece")
        .ok_or(MetadataError::BadSize(-1))?;
    if !(0..=(1 << 20)).contains(&piece) {
        return Err(MetadataError::BadPiece(0, 0));
    }
    Ok(piece as u32)
}

fn read_total_size(d: &Dict<'_>) -> Result<u32, MetadataError> {
    let size = d.int("total_size").ok_or(MetadataError::BadSize(-1))?;
    if size <= 0 || size as usize > MAX_METADATA_SIZE {
        return Err(MetadataError::TooLarge {
            claimed: size,
            max: MAX_METADATA_SIZE,
        });
    }
    Ok(size as u32)
}

/// The extended message id of the BEP 10 handshake itself.
pub const EXTENSION_HANDSHAKE_ID: u8 = 0;

/// The BEP 10 handshake payload: this client's extension map, and the size of
/// the metadata it holds when it has any (BEP 9).
///
/// `m` maps an extension's name to the id the *peer* must use when it sends
/// that extension to us, so `ut_metadata` here is our local id (BEP 10).
pub fn encode_handshake(metadata_size: Option<u32>) -> Vec<u8> {
    encode_handshake_with_pex(metadata_size,true)
}

pub fn encode_handshake_with_pex(metadata_size: Option<u32>, pex: bool) -> Vec<u8> {
    encode_handshake_full(metadata_size, pex, None)
}

/// The full BEP 10 handshake: also `p`, the port this client listens on,
/// which is how a peer that connected to us learns where to dial back.
pub fn encode_handshake_full(metadata_size: Option<u32>, pex: bool, listen_port: Option<u16>) -> Vec<u8> {
    let mut map = Dict::new();
    map.insert_str("ut_metadata", Value::Int(i64::from(UT_METADATA_ID)));
    // `ut_pex` is advertised in the same map: both extensions live on the one
    // BEP 10 handshake, and a peer that offers us PEX is what makes a magnet
    // resolvable when a tracker is unreachable (FR-18).
    if pex { map.insert_str("ut_pex", Value::Int(i64::from(UT_PEX_ID))); }
    let mut top = Dict::new();
    top.insert_str("m", Value::Dict(map));
    if let Some(size) = metadata_size {
        // Outside `m`: it describes what we hold, not an extension id.
        top.insert_str("metadata_size", Value::Int(i64::from(size)));
    }
    if let Some(port) = listen_port.filter(|p| *p != 0) {
        top.insert_str("p", Value::Int(i64::from(port)));
    }
    bencode::encode(&Value::Dict(top))
}

/// The listen port a peer gave in its BEP 10 handshake (`p`), if any.
pub fn decode_listen_port(payload: &[u8]) -> Option<u16> {
    let dict = bencode::decode_dict(payload).ok()?;
    dict.int("p").and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0)
}

/// What a peer's BEP 10 handshake says: the id *we* must use when asking it for
/// metadata, and the size of the metadata it holds, when it has any.
///
/// Ids are chosen by the receiver, so the peer's id is not ours to pick; the
/// size lets us start asking for the right pieces without a blind request.
pub fn decode_handshake(payload: &[u8]) -> Option<(u8, Option<u32>)> {
    let dict = bencode::decode_dict(payload).ok()?;
    let map = dict.dict("m")?;
    let id = map.int("ut_metadata")?;
    if !(1..=255).contains(&id) {
        // 0 is the handshake's own id, so it can never name an extension.
        return None;
    }
    let size = match dict.int("metadata_size") {
        Some(size) if size > 0 && size as usize <= MAX_METADATA_SIZE => Some(size as u32),
        _ => None,
    };
    Some((id as u8, size))
}

/// Wrap a bare information dictionary into a one-key `.torrent`.
///
/// BEP 9 transfers the *info dictionary*, not the file a user would open;
/// everything that parses a torrent therefore has to see it under `info`.
pub fn wrap_info_dict(info: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(info.len() + 8);
    out.extend_from_slice(b"d4:info");
    out.extend_from_slice(info);
    out.push(b'e');
    out
}

/// The byte range of the `info` dictionary inside a `.torrent`.
///
/// A client that holds a torrent can serve BEP 9 metadata from it without
/// keeping a second copy: the info dictionary is already in these bytes.
pub fn info_dict_range(raw: &[u8]) -> Option<std::ops::Range<usize>> {
    if raw.first() != Some(&b'd') {
        return None;
    }
    let mut pos = 1;
    while pos < raw.len() {
        if raw[pos] == b'e' {
            return None;
        }
        // A key: a length-prefixed byte string.
        let (key, next) = read_string(raw, pos)?;
        pos = next;
        // Its value.
        let end = skip_value(raw, pos)?;
        if key == b"info" {
            return Some(pos..end);
        }
        pos = end;
    }
    None
}

/// Read one length-prefixed bencode string, returning it and the offset after
/// it.
fn read_string(raw: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let colon = raw[pos..].iter().position(|c| *c == b':')?;
    let len: usize = std::str::from_utf8(&raw[pos..pos + colon]).ok()?.parse().ok()?;
    let start = pos + colon + 1;
    let end = start.checked_add(len)?;
    if end > raw.len() {
        return None;
    }
    Some((&raw[start..end], end))
}

/// The offset just past the bencode value that starts at `pos`.
fn skip_value(raw: &[u8], pos: usize) -> Option<usize> {
    match *raw.get(pos)? {
        b'i' => {
            let end = raw[pos..].iter().position(|c| *c == b'e')?;
            Some(pos + end + 1)
        }
        b'l' | b'd' => {
            let mut p = pos + 1;
            loop {
                match *raw.get(p)? {
                    b'e' => return Some(p + 1),
                    _ => p = skip_value(raw, p)?,
                }
            }
        }
        b'0'..=b'9' => read_string(raw, pos).map(|(_, end)| end),
        _ => None,
    }
}

/// Encode a `request` message: just the dictionary, keys in order (BEP 9).
pub fn encode_request(piece: u32) -> Vec<u8> {
    let mut d = Dict::new();
    d.insert_str("msg_type", Value::Int(i64::from(MessageType::Request.as_u8())));
    d.insert_str("piece", Value::Int(i64::from(piece)));
    bencode::encode(&Value::Dict(d))
}

/// Encode a `data` message: the dictionary, then the raw metadata bytes.
pub fn encode_data(piece: u32, total_size: u32, data: &[u8]) -> Vec<u8> {
    let mut d = Dict::new();
    d.insert_str("msg_type", Value::Int(i64::from(MessageType::Data.as_u8())));
    d.insert_str("piece", Value::Int(i64::from(piece)));
    d.insert_str("total_size", Value::Int(i64::from(total_size)));
    let mut out = bencode::encode(&Value::Dict(d));
    out.extend_from_slice(data);
    out
}

/// Encode a `reject` message.
pub fn encode_reject(piece: u32) -> Vec<u8> {
    let mut d = Dict::new();
    d.insert_str(
        "msg_type",
        Value::Int(i64::from(MessageType::Reject.as_u8())),
    );
    d.insert_str("piece", Value::Int(i64::from(piece)));
    bencode::encode(&Value::Dict(d))
}

/// Assemble a `.torrent` from pieces received out of order.
///
/// The piece bitmap is one bit per piece, so a magnet's metadata costs
/// `size / 8` bytes of state rather than a per-piece allocation (D-3, NFR-8).
pub struct Assembler {
    total_size: u32,
    pieces: u32,
    have: Vec<bool>,
    /// The assembled bytes, allocated once at the declared size.
    data: Vec<u8>,
    /// Whether the size is known yet (it arrives with the first message).
    sized: bool,
}

impl Assembler {
    /// An assembler that does not yet know the metadata size.
    pub fn new() -> Self {
        Self {
            total_size: 0,
            pieces: 0,
            have: Vec::new(),
            data: Vec::new(),
            sized: false,
        }
    }

    /// An assembler for a metadata size already announced, e.g. by a magnet or
    /// a `total_size` in a `request`.
    pub fn with_size(total_size: u32) -> Result<Self, MetadataError> {
        if total_size == 0 || total_size as usize > MAX_METADATA_SIZE {
            return Err(MetadataError::TooLarge {
                claimed: i64::from(total_size),
                max: MAX_METADATA_SIZE,
            });
        }
        let pieces = piece_count(total_size);
        Ok(Self {
            total_size,
            pieces,
            have: vec![false; pieces as usize],
            data: vec![0u8; total_size as usize],
            sized: true,
        })
    }

    pub fn total_size(&self) -> u32 {
        self.total_size
    }

    pub fn piece_count(&self) -> u32 {
        self.pieces
    }

    pub fn have_count(&self) -> u32 {
        self.have.iter().filter(|h| **h).count() as u32
    }

    pub fn is_complete(&self) -> bool {
        self.sized && self.have_count() == self.pieces
    }

    /// The pieces still missing, lowest first, for requesting them.
    pub fn missing(&self) -> Vec<u32> {
        (0..self.pieces)
            .filter(|i| !self.have[*i as usize])
            .collect()
    }

    /// Accept a data piece. Returns `true` when the metadata is now complete.
    pub fn add(&mut self, piece: u32, total_size: u32, data: &[u8]) -> Result<bool, MetadataError> {
        // The first message fixes the size; a later message that disagrees is
        // a protocol violation, because it would resize mid-transfer.
        if !self.sized {
            let fresh = Self::with_size(total_size)?;
            *self = fresh;
        } else if self.total_size != total_size {
            return Err(MetadataError::BadSize(i64::from(total_size)));
        }
        if piece >= self.pieces {
            return Err(MetadataError::BadPiece(piece, self.pieces));
        }
        let (start, end) = piece_range(self.total_size, piece).expect("piece is in range");
        if data.len() != end - start {
            return Err(MetadataError::ShortPiece);
        }
        self.data[start..end].copy_from_slice(data);
        self.have[piece as usize] = true;
        Ok(self.is_complete())
    }

    /// The assembled metadata, parsed. Returns `None` while incomplete.
    ///
    /// BEP 9 transfers the bare information dictionary, so it is wrapped into a
    /// one-key torrent before parsing. Parsing here means a caller never sees
    /// bytes that are not a real torrent, which is what stops a malicious peer
    /// from injecting a file layout (FR-1, NFR-25); the caller still has to
    /// check that the info hash is the one it asked for.
    pub fn take_torrent(&mut self) -> Option<Result<underpass_core::Torrent, String>> {
        let wrapped = self.take_wrapped()?;
        Some(parse_torrent(&wrapped).map_err(|e| e.to_string()))
    }

    /// The assembled metadata wrapped as a one-key torrent, unparsed, for a
    /// caller that handles a parse error itself. `None` while incomplete.
    pub fn take_wrapped(&mut self) -> Option<Vec<u8>> {
        if !self.is_complete() {
            return None;
        }
        let raw = std::mem::take(&mut self.data);
        // The piece bitmap resets so the assembler can be reused for a retry,
        // but the declared size is kept: it is still what the peers agreed on.
        self.have.iter_mut().for_each(|h| *h = false);
        Some(wrap_info_dict(&raw))
    }

    /// The assembled bytes, for inspection or for a store write.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}

impl Default for Assembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piece_count_uses_16k_pieces() {
        assert_eq!(piece_count(0), 0);
        assert_eq!(piece_count(1), 1);
        assert_eq!(piece_count(METADATA_PIECE_SIZE as u32), 1);
        assert_eq!(piece_count(METADATA_PIECE_SIZE as u32 + 1), 2);
        assert_eq!(piece_count(METADATA_PIECE_SIZE as u32 * 3), 3);
    }

    #[test]
    fn piece_range_covers_the_blob() {
        let total = METADATA_PIECE_SIZE as u32 * 2 + 100;
        assert_eq!(piece_range(total, 0), Some((0, METADATA_PIECE_SIZE)));
        assert_eq!(piece_range(total, 1), Some((METADATA_PIECE_SIZE, METADATA_PIECE_SIZE * 2)));
        let (s, e) = piece_range(total, 2).unwrap();
        assert_eq!((s, e), (METADATA_PIECE_SIZE * 2, total as usize));
        assert_eq!(piece_range(total, 3), None, "past the end");
    }

    #[test]
    fn a_request_round_trips() {
        let raw = encode_request(3);
        // BEP 9's own example encoding, so the framing cannot drift: the
        // payload is the dictionary, with no separate message-type byte.
        assert_eq!(
            raw,
            b"d8:msg_typei0e5:piecei3ee".to_vec(),
            "the request is the dictionary itself"
        );
        assert_eq!(decode(&raw).unwrap(), Message::Request { piece: 3 });
    }

    #[test]
    fn a_bep9_example_decodes() {
        // Straight from BEP 9: {"msg_type": 0, "piece": 0}
        assert_eq!(
            decode(b"d8:msg_typei0e5:piecei0ee").unwrap(),
            Message::Request { piece: 0 }
        );
    }

    #[test]
    fn a_data_message_round_trips() {
        let payload = vec![7u8; 100];
        let raw = encode_data(0, 5000, &payload);
        assert_eq!(
            decode(&raw).unwrap(),
            Message::Data {
                piece: 0,
                total_size: 5000,
                data: payload
            }
        );
    }

    #[test]
    fn a_reject_round_trips() {
        let raw = encode_reject(2);
        assert_eq!(decode(&raw).unwrap(), Message::Reject { piece: 2 });
    }

    #[test]
    fn an_unknown_type_is_rejected() {
        let mut d = Dict::new();
        d.insert_str("msg_type", Value::Int(9));
        d.insert_str("piece", Value::Int(0));
        let raw = bencode::encode(&Value::Dict(d));
        assert!(matches!(decode(&raw), Err(MetadataError::UnknownType(9))));
    }

    #[test]
    fn a_malformed_payload_is_rejected() {
        assert!(decode(&[]).is_err());
        assert!(decode(&[0, b'x', b'x']).is_err());
        // A leading type byte, which this client used to send, is not a
        // dictionary: real peers answer it by dropping the connection.
        assert!(decode(b"\x00d8:msg_typei0e5:piecei0ee").is_err());
    }

    #[test]
    fn an_oversized_total_size_is_refused() {
        // A data message claiming 10 MB is out of bounds (NFR-25).
        let raw = encode_data(0, 10_000_000, &[0u8; 16]);
        assert!(decode(&raw).is_err(), "a 10 MB torrent is out of bounds");
    }

    #[test]
    fn the_assembler_completes_out_of_order() {
        let total = (METADATA_PIECE_SIZE * 2 + 10) as u32;
        let mut a = Assembler::with_size(total).unwrap();
        assert_eq!(a.piece_count(), 3);
        assert_eq!(a.missing(), vec![0, 1, 2]);

        let blob: Vec<u8> = (0..total as usize).map(|i| (i % 251) as u8).collect();
        let mut done = false;
        // Out of order: last piece first.
        for p in [2u32, 0, 1] {
            let (s, e) = piece_range(total, p).unwrap();
            done = a.add(p, total, &blob[s..e]).unwrap();
        }
        assert!(done && a.is_complete());
        assert_eq!(a.bytes(), &blob[..]);
    }

    #[test]
    fn a_short_final_piece_is_accepted() {
        let total = (METADATA_PIECE_SIZE + 100) as u32;
        let mut a = Assembler::with_size(total).unwrap();
        let blob = vec![1u8; total as usize];
        let (_, e) = piece_range(total, 1).unwrap();
        a.add(1, total, &blob[METADATA_PIECE_SIZE..e]).unwrap();
        a.add(0, total, &blob[0..METADATA_PIECE_SIZE]).unwrap();
        assert!(a.is_complete());
    }

    #[test]
    fn a_piece_of_the_wrong_length_is_rejected() {
        let total = (METADATA_PIECE_SIZE * 2) as u32;
        let mut a = Assembler::with_size(total).unwrap();
        // A full-size piece claimed for the last one is wrong.
        assert_eq!(
            a.add(1, total, &vec![0u8; METADATA_PIECE_SIZE + 1]),
            Err(MetadataError::ShortPiece)
        );
    }

    #[test]
    fn a_piece_out_of_range_is_rejected() {
        let total = (METADATA_PIECE_SIZE) as u32;
        let mut a = Assembler::with_size(total).unwrap();
        assert!(matches!(
            a.add(5, total, &[0u8; 10]),
            Err(MetadataError::BadPiece(5, 1))
        ));
    }

    #[test]
    fn a_size_change_mid_transfer_is_rejected() {
        let total = (METADATA_PIECE_SIZE) as u32;
        let mut a = Assembler::with_size(total).unwrap();
        assert!(a.add(0, total, &vec![0u8; METADATA_PIECE_SIZE]).is_ok());
        // The peer now claims a different size.
        assert!(a.add(0, total * 2, &[0u8; 10]).is_err());
    }

    #[test]
    fn the_size_may_come_from_the_first_message() {
        let total = (METADATA_PIECE_SIZE + 5) as u32;
        let mut a = Assembler::new();
        assert!(!a.is_complete());
        a.add(0, total, &vec![3u8; METADATA_PIECE_SIZE]).unwrap();
        let (_, e) = piece_range(total, 1).unwrap();
        a.add(1, total, &vec![4u8; e - METADATA_PIECE_SIZE]).unwrap();
        assert!(a.is_complete());
    }

    #[test]
    fn a_completed_assembler_yields_a_parsed_torrent() {
        // Feed a real information dictionary through in pieces, the way a peer
        // sends it: the assembler wraps it before parsing.
        let info = sample_info();
        let total = info.len() as u32;
        assert!(total < METADATA_PIECE_SIZE as u32, "the sample is one piece");
        let mut a = Assembler::with_size(total).unwrap();
        a.add(0, total, &info).unwrap();
        assert!(a.is_complete());
        let parsed = a.take_torrent().expect("complete");
        let torrent = parsed.expect("the sample parses");
        assert_eq!(torrent.name, "meta.bin");
        // SHA-1 over the information dictionary *is* the v1 info hash.
        assert_eq!(
            torrent.info_hash,
            underpass_hash::hash_piece_v1(&info),
            "the hash is over the info dictionary"
        );
    }

    #[test]
    fn the_extension_handshake_names_ut_metadata() {
        let payload = encode_handshake(None);
        assert_eq!(decode_handshake(&payload), Some((UT_METADATA_ID, None)));
        // With metadata in hand the size goes out too, so a peer can plan its
        // requests instead of guessing (BEP 9).
        let payload = encode_handshake(Some(31_235));
        assert_eq!(
            decode_handshake(&payload),
            Some((UT_METADATA_ID, Some(31_235)))
        );
    }

    #[test]
    fn the_extension_handshake_names_ut_pex_too() {
        // FR-18: both extensions ride the one BEP 10 handshake, so a peer that
        // speaks PEX learns our id in the same message that carries ut_metadata.
        let payload = encode_handshake(None);
        assert_eq!(
            crate::pex::handshake_id(&payload),
            Some(crate::pex::UT_PEX_ID),
            "ut_pex is advertised alongside ut_metadata"
        );
        // And a peer that answers only ut_pex still reads back correctly.
        let mut map = Dict::new();
        map.insert_str("ut_pex", Value::Int(7));
        let mut top = Dict::new();
        top.insert_str("m", Value::Dict(map));
        assert_eq!(
            crate::pex::handshake_id(&bencode::encode(&Value::Dict(top))),
            Some(7),
            "the peer's chosen id is honoured"
        );
    }

    #[test]
    fn an_extension_handshake_without_ut_metadata_is_ignored() {
        // A peer that only speaks ut_pex: its map has no ut_metadata id, so we
        // have no id to send requests to (BEP 10).
        let mut map = Dict::new();
        map.insert_str("ut_pex", Value::Int(2));
        let mut top = Dict::new();
        top.insert_str("m", Value::Dict(map));
        let payload = bencode::encode(&Value::Dict(top));
        assert_eq!(decode_handshake(&payload), None);
        assert_eq!(decode_handshake(b"not bencode"), None);
        assert_eq!(decode_handshake(&[]), None);
    }

    #[test]
    fn the_info_dictionary_can_be_sliced_out_of_a_torrent() {
        // Serving metadata must hand over exactly the bytes the hash covers.
        let info = sample_info();
        let torrent = wrap_info_dict(&info);
        let range = info_dict_range(&torrent).expect("a torrent has an info dictionary");
        assert_eq!(&torrent[range.clone()], &info[..], "the slice is the dictionary itself");
        // And the slice re-parses to the same torrent, hash included.
        let reparsed = parse_torrent(&wrap_info_dict(&torrent[range])).expect("it parses");
        let original = parse_torrent(&torrent).expect("it parses");
        assert_eq!(reparsed.info_hash, original.info_hash);
    }

    #[test]
    fn bytes_without_an_info_dictionary_have_no_range() {
        assert_eq!(info_dict_range(b"not bencode"), None);
        assert_eq!(info_dict_range(&[]), None);
        // A dictionary whose keys are not `info`.
        assert_eq!(info_dict_range(b"d4:name3:abce"), None);
    }

    #[test]
    fn an_incomplete_assembler_yields_nothing() {
        let mut a = Assembler::with_size(1000).unwrap();
        assert!(a.take_torrent().is_none());
    }

    #[test]
    fn completed_metadata_that_is_not_a_torrent_is_reported() {
        // A peer that sends rubbish is caught by the parser, not accepted.
        let junk = vec![0xFFu8; 200];
        let total = junk.len() as u32;
        let mut a = Assembler::with_size(total).unwrap();
        a.add(0, total, &junk).unwrap();
        let parsed = a.take_torrent().expect("complete");
        assert!(parsed.is_err(), "rubbish is rejected, not accepted");
    }

    /// A minimal valid single-file `.torrent`.
    /// A valid information dictionary, which is what BEP 9 transfers.
    fn sample_info() -> Vec<u8> {
        let payload: Vec<u8> = (0..100u8).collect();
        let piece_hash = underpass_hash::hash_piece_v1(&payload);
        let mut info = Vec::new();
        info.push(b'd');
        info.extend_from_slice(b"6:lengthi100e4:name8:meta.bin12:piece lengthi16384e6:pieces20:");
        info.extend_from_slice(&piece_hash);
        info.push(b'e');
        info
    }

    #[test]
    fn the_handshake_carries_the_listen_port() {
        let payload = encode_handshake_full(None, true, Some(51413));
        assert_eq!(decode_listen_port(&payload), Some(51413));
        assert_eq!(decode_listen_port(&encode_handshake(None)), None);
        assert!(decode_handshake(&payload).is_some(), "the rest still decodes");
    }
}
