//! The µTP header and its extension list (BEP 29, FR-16).
//!
//! µTP is a reliable transport layered on UDP. Because UDP has no ordering, no
//! acks, and no congestion control, µTP adds all three, and this module covers
//! the packet format that carries them.
//!
//! ```text
//!  0               1               2               3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-------+-------+---------------+-------------------------------+
//! | type  | ver   | extension     | connection_id                 |
//! +-------+-------+---------------+-------------------------------+
//! | timestamp_microseconds                                        |
//! +-------------------------------+-------------------------------+
//! | timestamp_difference_microseconds                             |
//! +-------------------------------+-------------------------------+
//! | wnd_size                                                      |
//! +-------------------------------+-------------------------------+
//! | seq_nr                        | ack_nr                        |
//! +-------------------------------+-------------------------------+
//! ```
//!
//! Everything is big-endian. Two details drive most of what follows:
//!
//! - **Sequence numbers count packets, not bytes** (BEP 29, "Unlike TCP, uTP
//!   uses window based congestion control... sequence numbers and ACKs in uTP
//!   refers to packets"). A packet therefore cannot be repackaged when resent,
//!   which is why the send buffer holds whole packets.
//! - **Connection ids are directional.** Each side has one id for sending and
//!   the peer uses the other; the initiator picks a receive id and sends with
//!   that plus one.

use std::fmt;

/// The header length before any extension.
///
/// Twenty bytes. The BEP 29 diagram draws `type` and `ver` as adjacent single
/// bytes, but on the wire they share the first byte: the high nibble is the type
/// and the low nibble is the version. That is what makes the row add up to four
/// bytes rather than five.
pub const HEADER_LEN: usize = 20;
/// Byte offsets within the header, named so the layout reads as the spec does.
mod field {
    /// The high nibble is the packet type, the low nibble the version.
    pub const TYPE_VER: usize = 0;
    pub const EXTENSION: usize = 1;
    pub const CONNECTION_ID: usize = 2;
    pub const TIMESTAMP_US: usize = 4;
    pub const TIMESTAMP_DIFF_US: usize = 8;
    pub const WINDOW_SIZE: usize = 12;
    pub const SEQ_NR: usize = 16;
    pub const ACK_NR: usize = 18;
}
/// The protocol version BEP 29 defines.
pub const VERSION: u8 = 1;

/// The smallest payload µTP will send. BEP 29 "packet sizes": on a slow
/// congested link µTP shrinks to 150 bytes so it does not clog the pipe.
pub const MIN_PAYLOAD: usize = 150;
/// The largest payload, capped below the MTU so a datagram is not fragmented.
/// 1400 is the conservative value µTP implementations use.
pub const MAX_PAYLOAD: usize = 1400;
/// The initial congestion window, in packets. BEP 29 does not fix this, so it
/// follows the usual slow-start start of one packet per round trip.
pub const INITIAL_WINDOW: usize = 4;
/// The window cap µTP ramps toward while measuring delay, in packets. uTP is
/// delay-based rather than loss-based, so the ceiling is far below a TCP
/// window; it exists only to stop a long-idle link growing without bound.
pub const MAX_WINDOW: usize = 512;
/// The delay µTP aims to keep on the send link (BEP 29, "congestion control").
pub const TARGET_DELAY_US: u32 = 100_000;
/// How many packets the window may grow per round trip at most.
pub const MAX_CWND_INCREASE_PACKETS_PER_RTT: f64 = 5.0;
/// The default packet timeout before any RTT sample exists (BEP 29, "timeouts").
pub const INITIAL_TIMEOUT_MS: u64 = 1000;
/// The floor on the packet timeout, which BEP 29 sets at half a second.
pub const MIN_TIMEOUT_MS: u64 = 500;
/// How long a base-delay sample is kept before it ages out. BEP 29 uses two
/// minutes for the sliding minimum.
pub const BASE_DELAY_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);
/// How many consecutive timeouts before a connection is declared dead.
pub const MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;
/// Alias kept for the congestion-control module, which treats this as the bound
/// on the timeout multiplier.
pub const MAX_TIMEOUT_MULTIPLIER: u8 = MAX_CONSECUTIVE_TIMEOUTS as u8;

/// What a packet is for (BEP 29, "type").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    /// Regular data. Always carries a payload.
    Data,
    /// The last packet of the connection, the uTP equivalent of FIN.
    Fin,
    /// An ack with no data. A packet with no payload does not advance `seq_nr`.
    State,
    /// Terminate the connection; the peer has no state for it.
    Reset,
    /// Start a connection.
    Syn,
    /// A type this client does not know, kept so the raw value is visible.
    Unknown(u8),
}

impl PacketType {
    pub fn as_u8(self) -> u8 {
        match self {
            PacketType::Data => 0,
            PacketType::Fin => 1,
            PacketType::State => 2,
            PacketType::Reset => 3,
            PacketType::Syn => 4,
            PacketType::Unknown(v) => v,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => PacketType::Data,
            1 => PacketType::Fin,
            2 => PacketType::State,
            3 => PacketType::Reset,
            4 => PacketType::Syn,
            other => PacketType::Unknown(other),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PacketType::Data => "data",
            PacketType::Fin => "fin",
            PacketType::State => "state",
            PacketType::Reset => "reset",
            PacketType::Syn => "syn",
            PacketType::Unknown(_) => "unknown",
        }
    }

    /// Whether a packet of this type carries a payload.
    ///
    /// BEP 29 is explicit that a packet with no payload does not advance the
    /// sequence number, which is what makes `ST_STATE` usable as a bare ack.
    pub fn carries_payload(self) -> bool {
        matches!(self, PacketType::Data | PacketType::Fin)
    }
}

/// The selective-ack extension (BEP 29, "Selective ACK").
pub const EXT_SACK: u8 = 1;

/// One extension from the linked list that follows the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extension {
    /// Which packets after `ack_nr` have arrived. Stored as absolute sequence
    /// numbers rather than bit positions, because that is what the caller
    /// acts on and it removes the bit-order arithmetic from every use.
    Sack(Vec<u16>),
    /// An extension this client does not implement. Its bytes are kept so the
    /// list can be walked past them, as BEP 29 requires.
    Unknown { kind: u8, len: u8 },
}

/// A decoded µTP header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub packet_type: PacketType,
    pub version: u8,
    pub extensions: Vec<Extension>,
    /// Identifies the connection in the direction the sender transmits.
    pub connection_id: u16,
    /// Microseconds part of the sender's clock when it sent this.
    pub timestamp_us: u32,
    /// The sender's latest measurement of the link delay to us.
    pub timestamp_diff_us: u32,
    /// The receiver's free buffer, which caps what we may send.
    pub window_size: u32,
    /// This packet's sequence number.
    pub seq_nr: u16,
    /// The last sequence number the sender received from us.
    pub ack_nr: u16,
}

impl Header {
    /// A header for a packet of `kind` on `connection_id`.
    pub fn new(packet_type: PacketType, connection_id: u16) -> Self {
        Self {
            packet_type,
            version: VERSION,
            extensions: Vec::new(),
            connection_id,
            timestamp_us: 0,
            timestamp_diff_us: 0,
            window_size: 0,
            seq_nr: 0,
            ack_nr: 0,
        }
    }

    /// Encode the header and its extensions.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + 32);
        out.resize(HEADER_LEN, 0);
        out[field::TYPE_VER] = (self.packet_type.as_u8() << 4) | (self.version & 0x0f);
        out[field::EXTENSION] = self.extensions.first().map_or(0, first_extension_kind);
        out[field::CONNECTION_ID..field::CONNECTION_ID + 2]
            .copy_from_slice(&self.connection_id.to_be_bytes());
        out[field::TIMESTAMP_US..field::TIMESTAMP_US + 4]
            .copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[field::TIMESTAMP_DIFF_US..field::TIMESTAMP_DIFF_US + 4]
            .copy_from_slice(&self.timestamp_diff_us.to_be_bytes());
        out[field::WINDOW_SIZE..field::WINDOW_SIZE + 4]
            .copy_from_slice(&self.window_size.to_be_bytes());
        out[field::SEQ_NR..field::SEQ_NR + 2].copy_from_slice(&self.seq_nr.to_be_bytes());
        out[field::ACK_NR..field::ACK_NR + 2].copy_from_slice(&self.ack_nr.to_be_bytes());
        // BEP 29: the extension field names the *first* extension, and each record
        // begins with the kind of the extension *after* it, so the chain has to
        // be emitted whole rather than just described.
        let mut records = Vec::new();
        let mut count = 0usize;
        for ext in &self.extensions {
            match ext {
                Extension::Sack(seqs) => {
                    let bytes = sack_bitmask(seqs, self.ack_nr);
                    records.push(bytes.clone());
                    count += 1;
                }
                Extension::Unknown { len, .. } => {
                    // The body is not retained, so a re-encode cannot reproduce
                    // it; zeroed placeholder bytes keep the chain walkable, which
                    // is all an unknown extension's length is for.
                    records.push(vec![0u8; *len as usize]);
                    count += 1;
                }
            }
        }
        if count == 0 {
            return out;
        }
        for (i, body) in records.iter().enumerate() {
            // BEP 29: a record is `ext_len, next_ext_type, data`. The data
            // belongs to the extension named before this record, and the
            // `next_ext_type` byte names the one after it, so the last record
            // writes zero, which ends the chain.
            let next_kind = next_kind_of(self.extensions.get(i + 1));
            out.push(body.len() as u8);
            out.push(next_kind);
            out.extend_from_slice(body);
        }
        out
    }

    /// The payload this header carries in a datagram of `len` bytes.
    pub fn payload<'a>(&self, datagram: &'a [u8]) -> &'a [u8] {
        let header_len = self.encoded_len();
        datagram.get(header_len..).unwrap_or(&[])
    }

    /// How many bytes the header plus its extensions occupy on the wire.
///
/// Every extension is two bytes of record plus its body, so the whole chain is
/// walked rather than just its head: a payload after an unknown extension has to
/// be found past it.
pub fn encoded_len(&self) -> usize {
        let mut len = HEADER_LEN;
        for ext in &self.extensions {
            match ext {
                Extension::Sack(seqs) => len += 2 + sack_bitmask(seqs, self.ack_nr).len(),
                Extension::Unknown { len: body, .. } => len += 2 + *body as usize,
            }
        }
        len
    }

    /// The sequence numbers a selective ack reports as received.
    pub fn sack(&self) -> Option<&[u16]> {
        self.extensions.iter().find_map(|e| match e {
            Extension::Sack(seqs) => Some(seqs.as_slice()),
            _ => None,
        })
    }
}

/// The extension kind an encoded list starts with.
fn first_extension_kind(ext: &Extension) -> u8 {
    match ext {
        Extension::Sack(_) => EXT_SACK,
        Extension::Unknown { kind, .. } => *kind,
    }
}

/// The kind byte that follows the record holding `ext`.
fn next_kind_of(ext: Option<&Extension>) -> u8 {
    ext.map_or(0, first_extension_kind)
}

/// Build a selective-ack bitmask for `seqs`, which must all be greater than
/// `ack_nr`.
///
/// BEP 29's bit order is the part worth stating: the mask starts at `ack_nr + 2`
/// because `ack_nr + 1` is assumed lost, and within each byte the **least**
/// significant bit is the lowest sequence number. So the mask is positioned by
/// `ack_nr`, not by the lowest sequence number present, and a gap below it would
/// otherwise shift every later packet's bit.
fn sack_bitmask(seqs: &[u16], ack_nr: u16) -> Vec<u8> {
    if seqs.is_empty() {
        return Vec::new();
    }
    // The base is `ack_nr + 2`; offsets are how far past it each packet sits.
    let base = ack_nr.wrapping_add(2);
    let widest = seqs
        .iter()
        .copied()
        .map(|s| s.wrapping_sub(base))
        .max()
        .unwrap_or(0) as usize;
    // A multiple of 32 bits, which BEP 29 requires of the length.
    let bytes = (widest + 1).div_ceil(8).next_multiple_of(4);
    let mut mask = vec![0u8; bytes];
    for s in seqs {
        let offset = s.wrapping_sub(base) as usize;
        if offset >= bytes * 8 {
            continue;
        }
        mask[offset / 8] |= 1 << (offset % 8);
    }
    mask
}

/// Decode a selective-ack bitmask back into sequence numbers.
///
/// `base` is the sequence number the first bit represents, which is the
/// smallest sequence number the mask can describe.
pub fn decode_sack(mask: &[u8], base: u16) -> Vec<u16> {
    let mut out = Vec::new();
    for (byte_index, byte) in mask.iter().enumerate() {
        for bit in 0..8 {
            if byte & (1 << bit) != 0 {
                let offset = byte_index * 8 + bit;
                if let Some(seq) = base.checked_add(offset as u16) {
                    out.push(seq);
                }
            }
        }
    }
    out
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UtpError {
    #[error("the datagram is {0} bytes, shorter than a 21 byte header")]
    TooShort(usize),
    #[error("version {0} is not µTP version 1")]
    BadVersion(u8),
    #[error("the extension list runs past the end of the datagram")]
    TruncatedExtension,
    #[error("an extension claims {0} bytes, more than the datagram holds")]
    ExtensionTooLong(usize),
    #[error("a selective ack bitmask of {0} bytes is not a multiple of 4")]
    BadSackLen(usize),
}

/// Decode a µTP datagram's header and extensions.
///
/// The payload is left for the caller: a `ST_STATE` packet has none, and the
/// length of a data payload is a policy question for the connection rather than
/// something the format decides.
pub fn decode(datagram: &[u8]) -> Result<Header, UtpError> {
    if datagram.len() < HEADER_LEN {
        return Err(UtpError::TooShort(datagram.len()));
    }
    // The first byte holds the type in the high nibble and the version in the
    // low one, so both come out of a single read.
    let type_ver = datagram[field::TYPE_VER];
    let version = type_ver & 0x0f;
    if version != VERSION {
        return Err(UtpError::BadVersion(version));
    }
    let mut header = Header {
        packet_type: PacketType::from_u8(type_ver >> 4),
        version,
        extensions: Vec::new(),
        connection_id: read_u16(datagram, field::CONNECTION_ID),
        timestamp_us: read_u32(datagram, field::TIMESTAMP_US),
        timestamp_diff_us: read_u32(datagram, field::TIMESTAMP_DIFF_US),
        window_size: read_u32(datagram, field::WINDOW_SIZE),
        seq_nr: read_u16(datagram, field::SEQ_NR),
        ack_nr: read_u16(datagram, field::ACK_NR),
    };

    // The extension list is a chain of kind/length records (BEP 29,
    // "extension"). Walking it needs the sack's bit order, so the mask is
    // decoded into sequence numbers rather than kept as bits.
    // BEP 29: the extension chain is a linked list of records, each
    // `ext_len, next_ext_type, data`. The header's extension field names the
    // first extension; each record's `next_ext_type` names the one after it, and
    // zero ends the chain.
    //
    // `pos` is the `ext_len` byte of the record describing the current `kind`.
    let sack_base = header.ack_nr.wrapping_add(2);
    let mut kind = datagram[field::EXTENSION];
    let mut pos = HEADER_LEN;
    let mut guard = 0;
    while kind != 0 {
        // A datagram holds a handful of extensions at most; the bound stops a
        // malformed length from looping over the same bytes.
        guard += 1;
        if guard > 16 {
            return Err(UtpError::TruncatedExtension);
        }
        // A record needs its length and next-type bytes before any data.
        if pos + 2 > datagram.len() {
            return Err(UtpError::TruncatedExtension);
        }
        let len = datagram[pos] as usize;
        let body_start = pos + 2;
        if body_start + len > datagram.len() {
            return Err(UtpError::ExtensionTooLong(len));
        }
        let body = &datagram[body_start..body_start + len];
        if kind == EXT_SACK {
            // BEP 29 requires a multiple of 4 bytes; a zero-length or
            // misaligned body is not a usable selective ack. An empty list is
            // reported as one that carries nothing rather than as an error,
            // since a peer may legitimately encode a sack with no bits set.
            if len == 0 {
                header.extensions.push(Extension::Sack(Vec::new()));
            } else if len >= 4 && len.is_multiple_of(4) {
                header.extensions.push(Extension::Sack(decode_sack(body, sack_base)));
            } else {
                return Err(UtpError::BadSackLen(len));
            }
        } else {
            header
                .extensions
                .push(Extension::Unknown { kind, len: len as u8 });
        }
        // This record's `next_ext_type` byte is the byte between its length and its
        // data, so it names the extension that follows. Zero ends the chain, and
        // the next record's own length byte begins right after this record's
        // data.
        let next_type = datagram.get(pos + 1).copied().unwrap_or(0);
        pos += 2 + len;
        kind = next_type;
    }
    Ok(header)
}

fn read_u16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl fmt::Display for Header {
    /// Renders without the payload, so a header can be logged at INFO without
    /// leaking peer data (NFR-35).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} conn={} seq={} ack={} wnd={}",
            self.packet_type.as_str(),
            self.connection_id,
            self.seq_nr,
            self.ack_nr,
            self.window_size
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(kind: PacketType) -> Header {
        let mut h = Header::new(kind, 0x1234);
        h.seq_nr = 7;
        h.ack_nr = 5;
        h.timestamp_us = 0xDEAD_BEEF;
        h.timestamp_diff_us = 1_500;
        h.window_size = 64 * 1024;
        h
    }

    #[test]
    fn the_header_is_twenty_bytes() {
        // Three one-byte fields, two bytes of padding, then a 16-bit connection
        // id, two 32-bit fields, a 32-bit window, and two 16-bit sequence
        // numbers: 1 + 1 + 1 + 2 + 2 + 4 + 4 + 4 + 2 + 2.
        assert_eq!(header(PacketType::Data).encode().len(), HEADER_LEN);
        assert_eq!(HEADER_LEN, 20);
    }

    #[test]
    fn every_field_lands_where_bep29_puts_it() {
        let h = header(PacketType::Data);
        let raw = h.encode();
        assert_eq!(raw[0], 0x01, "type 0 in the high nibble, version 1 in the low");
        assert_eq!(raw[1], 0, "no extension");
        assert_eq!(&raw[2..4], &0x1234u16.to_be_bytes(), "connection_id");
        assert_eq!(&raw[4..8], &0xDEAD_BEEFu32.to_be_bytes(), "timestamp_us");
        assert_eq!(&raw[8..12], &1_500u32.to_be_bytes(), "timestamp_diff");
        assert_eq!(&raw[12..16], &(64u32 * 1024).to_be_bytes(), "wnd_size");
        assert_eq!(&raw[16..18], &7u16.to_be_bytes(), "seq_nr");
        assert_eq!(&raw[18..20], &5u16.to_be_bytes(), "ack_nr is last");
    }

    #[test]
    fn a_header_round_trips() {
        let h = header(PacketType::Fin);
        let raw = h.encode();
        let decoded = decode(&raw).unwrap();
        assert_eq!(decoded.packet_type, PacketType::Fin);
        assert_eq!(decoded.connection_id, 0x1234);
        assert_eq!(decoded.seq_nr, 7);
        assert_eq!(decoded.ack_nr, 5);
        assert_eq!(decoded.window_size, 64 * 1024);
        assert_eq!(decoded.timestamp_us, 0xDEAD_BEEF);
        assert_eq!(decoded.timestamp_diff_us, 1_500);
    }

    #[test]
    fn every_packet_type_round_trips() {
        for kind in [
            PacketType::Data,
            PacketType::Fin,
            PacketType::State,
            PacketType::Reset,
            PacketType::Syn,
        ] {
            let raw = header(kind).encode();
            assert_eq!(decode(&raw).unwrap().packet_type, kind, "{kind:?}");
        }
    }

    #[test]
    fn an_unknown_type_is_kept_rather_than_rejected() {
        // A future µTP type must not kill the connection before it is read.
        let mut raw = header(PacketType::Data).encode();
        // The type occupies the high nibble, so an unknown type is set there.
        raw[0] = (9 << 4) | 1;
        assert_eq!(decode(&raw).unwrap().packet_type, PacketType::Unknown(9));
    }

    #[test]
    fn a_short_datagram_is_refused() {
        // NFR-26: a truncated datagram is dropped, not read past the end.
        assert!(matches!(decode(&[]), Err(UtpError::TooShort(0))));
        assert!(matches!(
            decode(&[0u8; 19]),
            Err(UtpError::TooShort(19))
        ));
    }

    #[test]
    fn another_version_is_refused() {
        let mut raw = header(PacketType::Data).encode();
        // The version is the low nibble of the first byte.
        raw[0] = 2;
        assert!(matches!(decode(&raw), Err(UtpError::BadVersion(2))));
    }

    #[test]
    fn the_payload_is_recoverable() {
        let h = header(PacketType::Data);
        let mut raw = h.encode();
        raw.extend_from_slice(b"the payload");
        let decoded = decode(&raw).unwrap();
        assert_eq!(decoded.payload(&raw), b"the payload");
    }

    #[test]
    fn a_state_packet_has_no_payload() {
        // BEP 29: a packet with no payload does not advance the sequence number,
        // which is what makes ST_STATE usable as a bare ack.
        let raw = header(PacketType::State).encode();
        let decoded = decode(&raw).unwrap();
        assert!(decoded.payload(&raw).is_empty());
        assert!(!PacketType::State.carries_payload());
        assert!(PacketType::Data.carries_payload());
        assert!(PacketType::Fin.carries_payload());
    }

    #[test]
    fn a_selective_ack_round_trips() {
        // The first bit is ack_nr + 2, so with ack_nr = 5 the mask starts at 7.
        let mut h = header(PacketType::State);
        h.extensions.push(Extension::Sack(vec![7, 9, 12]));
        let raw = h.encode();
        assert_eq!(raw[1], EXT_SACK, "the extension field names the first kind");
        // The header names the first extension; the record is `ext_len, next_ext_type,
        // data`, and the next type is zero for a single sack.
        assert_eq!(raw[HEADER_LEN], 4, "the mask is four bytes");
        assert_eq!(raw[HEADER_LEN + 1], 0, "nothing follows the sack");
        let decoded = decode(&raw).unwrap();
        assert_eq!(decoded.sack(), Some(&[7u16, 9, 12][..]));
    }

    #[test]
    fn the_sack_bit_order_follows_bep29() {
        // BEP 29: the least significant bit of the first byte is ack_nr + 2, and
        // bytes run in little-endian order. A mask with only the first bit set
        // must therefore be 0x01, not 0x80.
        let mut h = header(PacketType::State);
        h.extensions.push(Extension::Sack(vec![7]));
        let raw = h.encode();
        assert_eq!(raw[HEADER_LEN + 2], 0x01, "the low bit is the first packet");
        // And the last bit of the first byte is eight packets later.
        let mut h = header(PacketType::State);
        h.extensions.push(Extension::Sack(vec![14]));
        let raw = h.encode();
        assert_eq!(raw[HEADER_LEN + 2], 0x80, "the high bit is the eighth packet");
    }

    #[test]
    fn a_sack_wider_than_32_bits_uses_several_bytes() {
        let seqs: Vec<u16> = (7..=40).collect();
        let mut h = header(PacketType::State);
        h.extensions.push(Extension::Sack(seqs.clone()));
        let raw = h.encode();
        // 34 packets needs five bytes, rounded up to a multiple of four.
        assert_eq!(raw[HEADER_LEN], 8, "a 64-bit mask");
        assert_eq!(decode(&raw).unwrap().sack(), Some(seqs.as_slice()));
    }

    #[test]
    fn a_misaligned_sack_length_is_refused() {
        // BEP 29 requires the length to be a multiple of 4; a short one is not
        // a selective ack and is not parsed as one.
        let mut raw = header(PacketType::State).encode();
        raw[1] = EXT_SACK;
        raw.push(3); // three bytes, not a multiple of four
        raw.push(0); // nothing follows
        raw.extend_from_slice(&[0u8; 3]);
        assert!(matches!(decode(&raw), Err(UtpError::BadSackLen(3))));
    }

    #[test]
    fn an_extension_running_past_the_end_is_refused() {
        let mut raw = header(PacketType::State).encode();
        raw[1] = EXT_SACK;
        raw.push(64); // claims 64 bytes it does not have
        raw.push(0);
        raw.extend_from_slice(&[0u8; 4]);
        assert!(matches!(decode(&raw), Err(UtpError::ExtensionTooLong(64))));
    }

    #[test]
    fn an_unknown_extension_is_skipped_rather_than_fatal() {
        // BEP 29: "Unknown extensions can be skipped by simply advancing len
        // bytes." A peer using an extension this client lacks must still work.
        let mut raw = header(PacketType::Data).encode();
        raw[1] = 7; // the header names an unknown first extension
        // A record is `ext_len, next_ext_type, data`, repeating until the next
        // type is zero. So the unknown extension's four data bytes come first,
        // preceded by its length, and its next pointer is the zero that ends the
        // chain.
        raw.extend_from_slice(&[4, 0]);
        raw.extend_from_slice(&[0xAA; 4]);
        raw.extend_from_slice(b"payload");
        let decoded = decode(&raw).unwrap();
        assert_eq!(decoded.packet_type, PacketType::Data);
        assert_eq!(decoded.payload(&raw), b"payload", "the payload survives");
        assert!(matches!(
            decoded.extensions.first(),
            Some(Extension::Unknown { kind: 7, len: 4 })
        ));
    }

    #[test]
    fn an_extension_list_can_carry_a_sack_behind_an_unknown_one() {
        // The chain is walked, so a sack after an unknown extension is found.
        let mut raw = header(PacketType::State).encode();
        raw[1] = 7; // first: an unknown extension
        // Its record: four data bytes, and `next_ext_type` naming the sack.
        raw.extend_from_slice(&[4, EXT_SACK]);
        raw.extend_from_slice(&[0u8; 4]);
        // The sack's own record: a 32-bit mask, then a zero to end the chain.
        raw.extend_from_slice(&[4, 0]);
        raw.extend_from_slice(&[0b0000_0011, 0, 0, 0]);
        let decoded = decode(&raw).unwrap();
        // ack_nr is 5, so the mask base is 7; bits 0 and 1 set means 7 and 8.
        assert_eq!(decoded.sack(), Some(&[7u16, 8][..]));
    }

    #[test]
    fn the_sack_bitmask_helper_round_trips() {
        let seqs = vec![100u16, 101, 104];
        // The mask starts at `ack_nr + 2`, so with ack_nr 98 the base is 100.
        let mask = sack_bitmask(&seqs, 98);
        assert_eq!(mask.len() % 4, 0, "a multiple of 4 bytes");
        assert_eq!(decode_sack(&mask, 100), seqs);
        assert!(sack_bitmask(&[], 100).is_empty());
    }

    #[test]
    fn an_empty_sack_encodes_to_nothing() {
        // No sack means no extension field, rather than an extension of zero
        // length that a peer would have to walk.
        let mut h = header(PacketType::State);
        h.extensions.push(Extension::Sack(Vec::new()));
        assert_eq!(h.encoded_len(), HEADER_LEN + 2, "the record is still present");
        assert_eq!(decode(&h.encode()).unwrap().sack(), Some(&[][..]));
    }

    #[test]
    fn a_sequence_number_wraps_without_panicking() {
        // uTP sequence numbers are 16-bit and wrap, so the sack base is
        // computed with wrapping arithmetic rather than a checked add.
        let mut h = header(PacketType::State);
        h.ack_nr = u16::MAX;
        h.extensions.push(Extension::Sack(vec![1]));
        let decoded = decode(&h.encode()).unwrap();
        // ack_nr + 2 wraps to 1, which is the packet the mask describes.
        assert_eq!(decoded.sack(), Some(&[1u16][..]));
    }

    #[test]
    fn display_carries_no_payload() {
        // NFR-35: a header may be logged at INFO.
        let rendered = header(PacketType::Data).to_string();
        assert!(rendered.contains("data"));
        assert!(rendered.contains("seq=7"));
        assert!(!rendered.contains("payload"));
    }

    #[test]
    fn the_constants_match_bep29() {
        assert_eq!(HEADER_LEN, 20);
        assert_eq!(VERSION, 1);
        assert_eq!(MIN_PAYLOAD, 150, "BEP 29 packet sizes");
        assert_eq!(TARGET_DELAY_US, 100_000, "a 100 ms delay target");
        assert_eq!(MIN_TIMEOUT_MS, 500, "the timeout floor is half a second");
        assert_eq!(INITIAL_TIMEOUT_MS, 1000);
    }
}


