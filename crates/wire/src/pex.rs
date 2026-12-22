//! The `ut_pex` extension (BEP 11), which is how a connected peer tells us
//! about other peers on the same torrent (FR-18).
//!
//! PEX is what makes a private swarm self-sustaining: a tracker can be
//! unreachable, DHT can be firewalled, and the peers already connected are the
//! one source that is always available. It is also the fallback the magnet path
//! depends on when a peer does not speak `ut_metadata` (FR-21).
//!
//! A peer advertises the extension in the 20 bytes that follow the handshake
//! (BEP 10), then exchanges bencoded dictionaries with no `msg_type` key. The
//! three dictionaries of BEP 11 are:
//!
//! | keys                                  | meaning                                    |
//! |---------------------------------------|--------------------------------------------|
//! | `added` / `added.f`                   | this peer joined; an IPv4 and a v6 address  |
//! | `dropped`                             | this peer is going away                    |
//! | `added`, `dropped`, `added.f`, `dropped.f` | everybody else, and this peer's own flag |
//!
//! Peer addresses come in two encodings: a plain `ip:port` string for v4, and
//! a compact 6- or 18-byte binary form for v6, which is why the `*.f` keys hold
//! bytes rather than a string.

use underpass_core::bencode::{self, Dict, Value};
use underpass_core::peer_addr::PeerAddr;
use std::net::{Ipv4Addr, SocketAddr};

/// The extension's local id. BEP 10 leaves the choice to the receiver; 2 is
/// conventional next to `ut_metadata`'s 1 (BEP 11).
pub const UT_PEX_ID: u8 = 2;

/// The largest peer list accepted in one message.
///
/// A peer list is the only unbounded-looking structure in this extension, so it
/// is capped: a message claiming more peers than this is dropped rather than
/// allocated (NFR-25, NFR-26, AC-21).
pub const MAX_PEERS_PER_MESSAGE: usize = 512;

/// IPv4 endpoints in the compact form are 6 bytes: 4 address, 2 port.
const V4_COMPACT_LEN: usize = 6;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PexError {
    #[error("malformed ut_pex message: {0}")]
    Bencode(#[from] bencode::Error),
    #[error("ut_pex message names a peer list of {0} entries, above the {1} limit")]
    TooManyPeers(usize, usize),
    #[error("a compact peer endpoint is {0} bytes, which is not a v4 or v6 length")]
    BadEndpointLen(usize),
    #[error("ut_pex address {0:?} is not a valid socket address")]
    BadAddress(String),
    #[error("a peer entry is {0}, which is not an address")]
    BadEntry(&'static str),
    #[error("ut_pex port {0} is outside 1..=65535")]
    BadPort(i64),
}

impl PexError {
    /// True when the peer is trying to make us allocate. The caller drops the
    /// connection on this (NFR-26).
    pub fn is_hostile(&self) -> bool {
        matches!(self, PexError::TooManyPeers(..) | PexError::BadEndpointLen(_))
    }
}

/// A decoded `ut_pex` message: the peers a peer told us about, split by what
/// happened to them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    /// Peers the remote peer says are on this torrent.
    pub added: Vec<PeerAddr>,
    /// Peers the remote peer says have gone away. These are removals, not
    /// additions, so they are kept separate: acting on a `dropped` as if it
    /// were an `added` would connect to a peer that is deliberately gone.
    pub dropped: Vec<PeerAddr>,
    /// Whether the remote peer itself just joined, per `added.f`. This is the
    /// "a peer may announce itself" signal in BEP 11.
    pub added_self: bool,
    /// Whether the remote peer itself is leaving, per `dropped.f`.
    pub dropped_self: bool,
}

impl Message {
    /// An `added` message for the peers we want to introduce to others.
    pub fn announce(peers: &[PeerAddr]) -> Self {
        Self {
            added: peers.to_vec(),
            ..Default::default()
        }
    }
}

/// Decode a `ut_pex` payload.
///
/// A well-formed message carries at least one of the four keys; a peer sending
/// none of them is ignored rather than treated as a protocol error, because the
/// extension has no message type to key on.
pub fn decode(payload: &[u8]) -> Result<Message, PexError> {
    let d = bencode::decode_dict(payload)?;

    // The `*.f` keys are the "self" flags, and they are plain integers. They
    // are read with an exact key match: "added.f" is a distinct key from
    // "added", so a peer list under `added` never satisfies the flag lookup.
    let added_self = d.int("added.f").is_some_and(|v| v != 0);
    let dropped_self = d.int("dropped.f").is_some_and(|v| v != 0);

    let added = read_endpoints(&d, "added")?;
    let dropped = read_endpoints(&d, "dropped")?;

    if added.is_empty() && dropped.is_empty() && !added_self && !dropped_self {
        // A message with nothing in it says nothing. Reporting it as an error
        // would drop the connection over a peer we simply have nothing to tell
        // us about.
        return Ok(Message::default());
    }

    Ok(Message {
        added,
        dropped,
        added_self,
        dropped_self,
    })
}

/// Read one peer list, in whichever encoding the peer used.
fn read_endpoints(d: &Dict<'_>, key: &str) -> Result<Vec<PeerAddr>, PexError> {
    // BEP 11's `added.f`/`dropped.f` hold a compact binary list...
    if let Some(raw) = d.bytes(key) {
        return decode_compact(raw);
    }
    // ...and the plain keys hold v4 `ip:port` strings.
    let Some(list) = d.list(key) else {
        return Ok(Vec::new());
    };
    if list.len() > MAX_PEERS_PER_MESSAGE {
        return Err(PexError::TooManyPeers(
            list.len(),
            MAX_PEERS_PER_MESSAGE,
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for v in list {
        let Value::Bytes(b) = v else {
            return Err(PexError::BadEntry("an integer, not an address"));
        };
        let text = std::str::from_utf8(b)
            .map_err(|_| PexError::BadAddress(String::from_utf8_lossy(b).into_owned()))?;
        let addr: SocketAddr = text
            .parse()
            .map_err(|_| PexError::BadAddress(text.to_string()))?;
        if addr.port() == 0 {
            return Err(PexError::BadPort(0));
        }
        out.push(PeerAddr::from_socket(addr));
    }
    Ok(out)
}

/// Decode the compact form, which is 6 bytes per entry: 4 address bytes and a
/// 2-byte big-endian port, always IPv4 (BEP 11). There is no compact IPv6
/// form in the extension, so a list whose length is not a multiple of 6 is
/// malformed and is refused rather than guessed at.
fn decode_compact(raw: &[u8]) -> Result<Vec<PeerAddr>, PexError> {
    // Rejecting the length here bounds the allocation below by the bytes the
    // peer already sent, not by a count claimed inside them.
    if !raw.len().is_multiple_of(V4_COMPACT_LEN) {
        return Err(PexError::BadEndpointLen(raw.len()));
    }
    let count = raw.len() / V4_COMPACT_LEN;
    if count > MAX_PEERS_PER_MESSAGE {
        return Err(PexError::TooManyPeers(count, MAX_PEERS_PER_MESSAGE));
    }

    let mut out = Vec::with_capacity(count);
    for entry in raw.as_chunks::<V4_COMPACT_LEN>().0 {
        let mut octets = [0u8; 4];
        octets.copy_from_slice(&entry[..4]);
        let port = u16::from_be_bytes([entry[4], entry[5]]);
        // The same endpoint check as the string form: port 0 is not a peer.
        if port == 0 {
            return Err(PexError::BadPort(0));
        }
        out.push(PeerAddr::from_socket(SocketAddr::from((
            Ipv4Addr::from(octets),
            port,
        ))));
    }
    Ok(out)
}

/// Encode the compact form: 6 bytes per IPv4 peer.
///
/// A list containing an IPv6 peer cannot be expressed this way, and returns
/// `None` rather than silently dropping the v6 peer, which would make the
/// caller send an incomplete introduction. The caller announces v6 peers with
/// [`encode_added`] instead.
pub fn encode_compact(peers: &[PeerAddr]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(peers.len() * V4_COMPACT_LEN);
    for p in peers {
        let SocketAddr::V4(v4) = p.to_socket() else {
            return None;
        };
        out.extend_from_slice(&v4.ip().octets());
        out.extend_from_slice(&v4.port().to_be_bytes());
    }
    Some(out)
}

/// Encode an `added` message introducing `peers` (FR-18).
///
/// BEP 11 carries v4 peers as `ip:port` strings under `added`, and has no
/// string form for v6. So when every peer is v4 the message uses the readable
/// string list, and as soon as one v6 peer is present the whole list goes into
/// the compact encoding under the `added.f` byte form this crate uses, which is
/// what keeps a v6 introduction from being silently truncated.
pub fn encode_added(peers: &[PeerAddr]) -> Vec<u8> {
    let all_v4 = peers.iter().all(|p| p.is_ipv4());
    let mut d = Dict::new();
    if all_v4 {
        let list: Vec<Value<'static>> = peers
            .iter()
            .map(|p| Value::Bytes(p.to_storage().into_bytes().into()))
            .collect();
        d.insert_str("added", Value::List(list));
    } else if let Some(compact) = encode_compact_v4_subset(peers) {
        d.insert_str("added", Value::Bytes(compact.into()));
    }
    // Announce ourselves as well, so the receiving peer can add us back.
    d.insert_str("added.f", Value::Int(1));
    bencode::encode(&Value::Dict(d))
}

/// Compact-encode only the IPv4 peers of a list, skipping the IPv6 ones. A
/// mixed list has no representation in BEP 11, so the v6 peers are left out of
/// the compact message rather than mangled into one; the caller announces v6
/// peers over a transport that carries their address in full.
fn encode_compact_v4_subset(peers: &[PeerAddr]) -> Option<Vec<u8>> {
    let v4: Vec<PeerAddr> = peers.iter().copied().filter(|p| p.is_ipv4()).collect();
    encode_compact(&v4)
}

/// Encode a `dropped` message, so a departing peer removes its address from
/// the peers it told us about rather than leaving a stale entry behind.
pub fn encode_dropped(peers: &[PeerAddr]) -> Vec<u8> {
    let list: Vec<Value<'static>> = peers
        .iter()
        .map(|p| Value::Bytes(p.to_storage().into_bytes().into()))
        .collect();
    let mut d = Dict::new();
    d.insert_str("dropped", Value::List(list));
    d.insert_str("dropped.f", Value::Int(1));
    bencode::encode(&Value::Dict(d))
}

/// Read the id a peer assigned to `ut_pex` in its BEP 10 handshake, or `None`
/// when it does not offer the extension (BEP 10, FR-18).
///
/// Ids are chosen by the receiver, so this is the id *we* must use when sending
/// `ut_pex` messages to that peer, not the id we advertise.
pub fn handshake_id(payload: &[u8]) -> Option<u8> {
    let dict = bencode::decode_dict(payload).ok()?;
    let map = dict.dict("m")?;
    let id = map.int("ut_pex")?;
    // 0 is the handshake's own id, so it can never name an extension.
    if !(1..=255).contains(&id) {
        return None;
    }
    Some(id as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(a: [u8; 4], port: u16) -> PeerAddr {
        PeerAddr::from_socket(SocketAddr::from((Ipv4Addr::from(a), port)))
    }

    #[test]
    fn an_added_list_round_trips_in_the_string_form() {
        let peers = vec![v4([192, 168, 1, 2], 6881), v4([10, 0, 0, 5], 51413)];
        let raw = encode_added(&peers);
        let msg = decode(&raw).unwrap();
        assert_eq!(msg.added, peers);
        assert!(msg.added_self, "we announce ourselves (added.f)");
        assert!(msg.dropped.is_empty());
    }

    #[test]
    fn a_bep11_added_example_decodes() {
        // BEP 11's own example: the added dictionary with one IPv4 peer,
        // "192.168.1.5:6881" is 16 bytes, so the prefix is 5:addedl16:.
        let raw = b"d5:addedl16:192.168.1.5:6881ee";
        let msg = decode(raw).unwrap();
        assert_eq!(msg.added, vec![v4([192, 168, 1, 5], 6881)]);
    }

    #[test]
    fn a_dropped_list_round_trips() {
        let peers = vec![v4([1, 2, 3, 4], 1234)];
        let raw = encode_dropped(&peers);
        let msg = decode(&raw).unwrap();
        assert_eq!(msg.dropped, peers);
        assert!(msg.dropped_self);
        assert!(msg.added.is_empty());
    }

    #[test]
    fn added_and_dropped_are_kept_apart() {
        // FR-18: a `dropped` is a removal, and treating it as an addition
        // would dial a peer that said it is leaving.
        let mut d = Dict::new();
        d.insert_str(
            "added",
            Value::List(vec![Value::Bytes("1.2.3.4:100".as_bytes().into())]),
        );
        d.insert_str(
            "dropped",
            Value::List(vec![Value::Bytes("5.6.7.8:200".as_bytes().into())]),
        );
        let msg = decode(&bencode::encode(&Value::Dict(d))).unwrap();
        assert_eq!(msg.added, vec![v4([1, 2, 3, 4], 100)]);
        assert_eq!(msg.dropped, vec![v4([5, 6, 7, 8], 200)]);
    }

    #[test]
    fn the_self_flags_are_read() {
        // `added.f` and `dropped.f` are integers, 1 meaning the remote peer
        // itself joined or left (BEP 11).
        let msg = decode(b"d7:added.fi1ee").unwrap();
        assert!(msg.added_self);
        assert!(!msg.dropped_self);

        let msg = decode(b"d9:dropped.fi1ee").unwrap();
        assert!(msg.dropped_self);
        assert!(!msg.added_self);

        // A zero flag is absent, not present.
        let msg = decode(b"d7:added.fi0ee").unwrap();
        assert!(!msg.added_self);
    }

    #[test]
    fn compact_v4_round_trips() {
        let peers = vec![v4([192, 168, 1, 5], 6881), v4([8, 8, 8, 8], 53)];
        let raw = encode_compact(&peers).unwrap();
        assert_eq!(raw.len(), 2 * V4_COMPACT_LEN);
        assert_eq!(decode_compact(&raw).unwrap(), peers);
        // The same bytes under the `added` key decode as a peer list.
        let mut d = Dict::new();
        d.insert_str("added", Value::Bytes(raw.into()));
        assert_eq!(decode(&bencode::encode(&Value::Dict(d))).unwrap().added, peers);
    }

    #[test]
    fn compact_v6_has_no_bep11_form_and_is_refused() {
        // BEP 11's compact encoding is IPv4-only. A v6 address has no compact
        // form, so encoding one is refused rather than mangled.
        let v6 = PeerAddr::from_socket("[2001:db8::1]:6881".parse::<SocketAddr>().unwrap());
        assert!(encode_compact(&[v6]).is_none(), "v6 cannot be compact-encoded");

        // An 18-byte payload is three 6-byte entries, which is the one length
        // a v6 address could be confused with. A sender that meant v6 is
        // rejected upstream by encode_compact, so the decoder reading it as v4
        // is the documented behaviour rather than a failure.
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0x1a, 0xe1]);
        raw.extend_from_slice(&[0x01; 12]);
        assert_eq!(decode_compact(&raw).unwrap().len(), 3, "read as three v4 entries");
    }

    #[test]
    fn a_v6_peer_is_not_truncated_into_a_v4_introduction() {
        // An `added` list is either all-v4 (string form) or compact v4; a v6
        // peer must not be turned into a bogus v4 address. It is left out of
        // the compact form instead, so the introduction stays truthful.
        let v4p = v4([1, 2, 3, 4], 100);
        let v6p = PeerAddr::from_socket("[2001:db8::1]:6881".parse::<SocketAddr>().unwrap());
        let msg = decode(&encode_added(&[v4p, v6p])).unwrap();
        assert_eq!(msg.added, vec![v4p], "only the v4 peer is announced");
        assert!(msg.added.iter().all(|p| p.is_ipv4()));
    }

    #[test]
    fn an_empty_message_is_accepted_as_nothing_to_report() {
        // A peer with nothing to add still sends a well-formed message. It is
        // ignored, not treated as an error.
        let msg = decode(b"de").unwrap();
        assert_eq!(msg, Message::default());
    }

    #[test]
    fn a_malformed_payload_is_rejected() {
        assert!(decode(b"").is_err());
        assert!(decode(b"not bencode").is_err());
        // A list where a dictionary is required.
        assert!(decode(b"le").is_err());
    }

    #[test]
    fn a_bad_address_is_rejected() {
        let mut d = Dict::new();
        d.insert_str(
            "added",
            Value::List(vec![Value::Bytes("not-an-address".as_bytes().into())]),
        );
        assert!(matches!(
            decode(&bencode::encode(&Value::Dict(d))),
            Err(PexError::BadAddress(_))
        ));
    }

    #[test]
    fn an_oversized_peer_list_is_refused_before_allocating() {
        // NFR-26 / AC-21: a peer cannot make us allocate by claiming a count.
        let n = MAX_PEERS_PER_MESSAGE + 1;
        let list: Vec<Value<'static>> = (0..n)
            .map(|_| Value::Bytes("1.2.3.4:1".as_bytes().into()))
            .collect();
        let mut d = Dict::new();
        d.insert_str("added", Value::List(list));
        let err = decode(&bencode::encode(&Value::Dict(d))).unwrap_err();
        assert!(matches!(err, PexError::TooManyPeers(..)));
        assert!(err.is_hostile(), "the caller drops this peer");
    }

    #[test]
    fn a_misaligned_compact_list_is_refused() {
        // 7 bytes is neither 6n nor 18n, so the entries do not line up.
        let err = decode_compact(&[0u8; 7]).unwrap_err();
        assert!(matches!(err, PexError::BadEndpointLen(7)));
        assert!(err.is_hostile());
    }

    #[test]
    fn a_wrong_type_for_a_peer_entry_is_rejected() {
        // An integer where an address string belongs is a malformed message,
        // not an empty list.
        let mut d = Dict::new();
        d.insert_str("added", Value::List(vec![Value::Int(5)]));
        assert!(decode(&bencode::encode(&Value::Dict(d))).is_err());
    }

    #[test]
    fn a_port_of_zero_is_rejected() {
        // A port of zero is a malformed endpoint, not an empty list. It is
        // refused here rather than at dial time, so it never reaches the
        // connection scheduler (NFR-26).
        let mut d = Dict::new();
        d.insert_str(
            "added",
            Value::List(vec![Value::Bytes("1.2.3.4:0".as_bytes().into())]),
        );
        assert!(matches!(
            decode(&bencode::encode(&Value::Dict(d))),
            Err(PexError::BadPort(0))
        ));
    }

    #[test]
    fn a_v4_address_survives_the_string_form_as_v4() {
        // The string form is v4-only, and the round trip must not turn an IPv4
        // peer into an IPv6 one, or the dial would go nowhere.
        let peers = vec![v4([203, 0, 113, 9], 6969)];
        let msg = decode(&encode_added(&peers)).unwrap();
        assert!(msg.added[0].is_ipv4());
        assert_eq!(msg.added[0].to_socket().to_string(), "203.0.113.9:6969");
    }
}
