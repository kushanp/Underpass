//! Mainline DHT wire protocol: KRPC over bencode (FR-17).
//!
//! A KRPC message is a bencode dictionary with `t` (a byte string holding two
//! ASCII letters), `y` (the query type), and then a per-type body. This module
//! encodes and decodes those messages and nothing else; the routing table and
//! the query machinery live in the parent module.

use underpass_core::bencode::{self, Dict, Value};
use underpass_core::PeerAddr;

/// A 20-byte DHT node id (the SHA-1 of a node's address).
pub type NodeId = [u8; 20];

/// The largest KRPC message accepted (NFR-25, NFR-26). A real response with a
/// full bucket of nodes is a few hundred bytes; 1 KiB is generous and bounds
/// what a hostile node can force the client to allocate.
pub const MAX_MESSAGE_BYTES: usize = 1024;

/// A KRPC query type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryType {
    Ping,
    FindNode,
    GetPeers,
    AnnouncePeer,
    GetNodes,
}

impl QueryType {
    pub fn as_str(self) -> &'static str {
        match self {
            QueryType::Ping => "ping",
            QueryType::FindNode => "find_node",
            QueryType::GetPeers => "get_peers",
            QueryType::AnnouncePeer => "announce_peer",
            QueryType::GetNodes => "get_nodes",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ping" => QueryType::Ping,
            "find_node" => QueryType::FindNode,
            "get_peers" => QueryType::GetPeers,
            "announce_peer" => QueryType::AnnouncePeer,
            "get_nodes" => QueryType::GetNodes,
            _ => return None,
        })
    }
}

/// A decoded KRPC message (FR-17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A query from another node.
    Query {
        transaction: [u8; 2],
        query: QueryType,
        /// The responder's node id, when the query carries one.
        id: Option<NodeId>,
        /// The target of a `find_node` or `get_peers` query.
        target: Option<NodeId>,
        /// The port an `announce_peer` is registering.
        port: Option<u16>,
        /// The token an `announce_peer` presents.
        token: Option<String>,
    },
    /// A response to a query this client sent.
    Response {
        transaction: [u8; 2],
        id: Option<NodeId>,
        /// Nodes returned by a `find_node`, `get_nodes`, or `ping`.
        nodes: Vec<CompactNode>,
        /// Values returned by a `get_peers`: either a peer address or a token.
        values: Vec<CompactInfo>,
        /// Our address as the responder saw it (BEP 42 `ip`), IPv4 only.
        ip: Option<PeerAddr>,
    },
    /// An error response, e.g. for a malformed request.
    Error {
        transaction: [u8; 2],
        code: i64,
        message: String,
    },
}

/// A node in compact form: 20-byte id plus 6-byte address (FR-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactNode {
    pub id: NodeId,
    pub addr: PeerAddr,
}

/// A `get_peers` value: either a peer address or a token the client must
/// present to announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactInfo {
    Peer(PeerAddr),
    Token(TokenValue),
}

/// The longest token this client keeps. BEP 5 leaves the length to the
/// issuing node (libtorrent sends 4 bytes, others up to 20); a longer one is
/// not worth storing.
pub const MAX_TOKEN_LEN: usize = 32;

/// A `get_peers` token, kept byte for byte because `announce_peer` must
/// present exactly what the node issued (BEP 5).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TokenValue {
    len: u8,
    bytes: [u8; MAX_TOKEN_LEN],
}

impl TokenValue {
    /// A token from its wire bytes; `None` when empty or too long.
    pub fn from_slice(raw: &[u8]) -> Option<Self> {
        if raw.is_empty() || raw.len() > MAX_TOKEN_LEN {
            return None;
        }
        let mut bytes = [0u8; MAX_TOKEN_LEN];
        bytes[..raw.len()].copy_from_slice(raw);
        Some(Self {
            len: raw.len() as u8,
            bytes,
        })
    }

    /// The token exactly as the node sent it.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

impl From<[u8; 16]> for TokenValue {
    fn from(raw: [u8; 16]) -> Self {
        Self::from_slice(&raw).expect("16 bytes fit")
    }
}

impl std::fmt::Debug for TokenValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TokenValue({:02x?})", self.as_bytes())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("malformed bencode: {0}")]
    Bencode(#[from] bencode::Error),
    #[error("missing or malformed {0}")]
    Missing(&'static str),
    #[error("transaction id is not two bytes")]
    BadTransaction,
    #[error("a {0} argument is the wrong length")]
    BadArgument(&'static str),
    #[error("unknown message type {0}")]
    BadType(&'static str),
    #[error("node id is not 20 bytes")]
    BadNodeId,
}

/// Decode a KRPC message from a datagram.
pub fn decode(data: &[u8]) -> Result<Message, ProtocolError> {
    if data.len() > MAX_MESSAGE_BYTES {
        // A hostile node must not be able to force a large parse (NFR-25).
        return Err(ProtocolError::Bencode(bencode::Error::LengthOverflow(
            data.len(),
        )));
    }
    let d = bencode::decode_dict(data)?;
    let transaction = transaction_of(&d)?;
    let y_raw = d.bytes("y").ok_or(ProtocolError::BadType("message type"))?;
    // Compare the message type in place: the borrow of `d` must outlive the
    // match, so the byte slice is used rather than an owned String.
    match y_raw {
        b"q" => {
            let q_raw = d.bytes("q").ok_or(ProtocolError::BadType("query type"))?;
            let query = QueryType::parse(&String::from_utf8_lossy(q_raw))
                .ok_or(ProtocolError::BadType("query type"))?;
            let argument = d.dict("a").ok_or(ProtocolError::Missing("a"))?;
            let id = match argument.bytes("id") {
                Some(b) => Some(node_id(b)?),
                None => None,
            };
            // `find_node` names a `target`; `get_peers` and `announce_peer`
            // name an `info_hash` (BEP 5). Either fills the same field.
            let target = match argument.bytes("target").or_else(|| argument.bytes("info_hash")) {
                Some(b) => Some(node_id(b)?),
                None => None,
            };
            let port = match argument.int("port") {
                Some(p) if (1..=65535).contains(&p) => Some(p as u16),
                Some(_) => return Err(ProtocolError::BadArgument("port")),
                None => None,
            };
            let token = argument.bytes("token").map(|t| String::from_utf8_lossy(t).into_owned());
            Ok(Message::Query {
                transaction,
                query,
                id,
                target,
                port,
                token,
            })
        }
        b"r" => {
            // BEP 5 puts the responder's id, its nodes, and its values inside
            // the "r" dictionary, not at the top level.
            let body = d.dict("r").ok_or(ProtocolError::Missing("r"))?;
            let id = match body.bytes("id") {
                Some(b) => Some(node_id(b)?),
                None => None,
            };
            let mut nodes = Vec::new();
            if let Some(raw) = body.bytes("nodes") {
                nodes = decode_compact_nodes(raw)?;
            }
            let mut values = Vec::new();
            if let Some(list) = body.list("values") {
                for v in list {
                    // A 6-byte value is an IPv4 peer (BEP 5). Anything else
                    // (an IPv6 peer, which BEP 32 sends elsewhere, or junk) is
                    // skipped.
                    if let Value::Bytes(b) = v {
                        if b.len() == 6 {
                            if let Some(addr) = decode_compact_peer(b) {
                                values.push(CompactInfo::Peer(addr));
                            }
                        }
                    }
                }
            }
            // The token lives beside the values, at `r.token`, and is an
            // opaque byte string of the node's choosing (BEP 5). Reading it
            // from inside `values`, and only at 16 bytes, meant no real node's
            // token was ever kept, so no announce was ever sent.
            if let Some(t) = body.bytes("token").and_then(TokenValue::from_slice) {
                values.push(CompactInfo::Token(t));
            }
            // BEP 42 puts the requester's address at the top level.
            let ip = d.bytes("ip").filter(|b| b.len() == 6).and_then(decode_compact_peer);
            Ok(Message::Response {
                transaction,
                id,
                nodes,
                values,
                ip,
            })
        }
        b"e" => {
            // BEP 5 sends the error as a list, `[code, message]`. A
            // dictionary form is accepted too, since this client used to send
            // one; reading only that form counted every real node's error as
            // malformed.
            let (code, message) = if let Some(list) = d.list("e") {
                let code = match list.first() {
                    Some(Value::Int(c)) => *c,
                    _ => 0,
                };
                let message = match list.get(1) {
                    Some(Value::Bytes(m)) => String::from_utf8_lossy(m).into_owned(),
                    _ => String::new(),
                };
                (code, message)
            } else {
                let body = d.dict("e").ok_or(ProtocolError::Missing("e"))?;
                let code = body.int("e").unwrap_or(0);
                let message = body
                    .bytes("m")
                    .map(|m| String::from_utf8_lossy(m).into_owned())
                    .unwrap_or_default();
                (code, message)
            };
            Ok(Message::Error {
                transaction,
                code,
                message,
            })
        }
        other => Err(ProtocolError::BadType(
            if other.is_empty() { "empty" } else { "unknown" },
        )),
    }
}

/// The two-byte transaction id, which the client must echo in its response.
fn transaction_of(d: &Dict<'_>) -> Result<[u8; 2], ProtocolError> {
    let raw = d.bytes("t").ok_or(ProtocolError::BadTransaction)?;
    if raw.len() != 2 {
        return Err(ProtocolError::BadTransaction);
    }
    Ok([raw[0], raw[1]])
}

fn node_id(raw: &[u8]) -> Result<NodeId, ProtocolError> {
    if raw.len() != 20 {
        return Err(ProtocolError::BadNodeId);
    }
    let mut id = [0u8; 20];
    id.copy_from_slice(raw);
    Ok(id)
}

/// Decode a run of 26-byte compact nodes.
pub fn decode_compact_nodes(raw: &[u8]) -> Result<Vec<CompactNode>, ProtocolError> {
    if !raw.len().is_multiple_of(26) {
        return Err(ProtocolError::BadArgument("nodes"));
    }
    let mut out = Vec::with_capacity(raw.len() / 26);
    for chunk in raw.as_chunks::<26>().0 {
        let mut id = [0u8; 20];
        id.copy_from_slice(&chunk[..20]);
        let Some(addr) = decode_compact_peer(&chunk[20..]) else {
            continue;
        };
        out.push(CompactNode { id, addr });
    }
    Ok(out)
}

/// Decode a 6-byte compact address: 4 IPv4 bytes and a 2-byte port.
pub fn decode_compact_peer(raw: &[u8]) -> Option<PeerAddr> {
    if raw.len() != 6 {
        return None;
    }
    let ip = std::net::Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]);
    let port = u16::from_be_bytes([raw[4], raw[5]]);
    if port == 0 {
        return None;
    }
    Some(PeerAddr::new(ip, port))
}

/// Encode an address in the 6-byte compact form.
pub fn encode_compact_peer(addr: PeerAddr) -> [u8; 6] {
    let socket = addr.to_socket();
    match socket {
        std::net::SocketAddr::V4(v4) => {
            let o = v4.ip().octets();
            let p = v4.port().to_be_bytes();
            [o[0], o[1], o[2], o[3], p[0], p[1]]
        }
        // A v6 address has no compact form; an all-zero entry is skipped by
        // every implementation, so it is safe to emit.
        std::net::SocketAddr::V6(_) => [0u8; 6],
    }
}

/// Encode a node in the 26-byte compact form, or `None` for an address with no
/// compact representation.
pub fn encode_compact_node(node: &CompactNode) -> Option<[u8; 26]> {
    let peer = encode_compact_peer(node.addr);
    if peer[..4] == [0, 0, 0, 0] {
        return None;
    }
    let mut out = [0u8; 26];
    out[..20].copy_from_slice(&node.id);
    out[20..].copy_from_slice(&peer);
    Some(out)
}

/// Build a query message.
pub fn encode_query(
    transaction: [u8; 2],
    query: QueryType,
    id: &NodeId,
    target: Option<&NodeId>,
    port: Option<u16>,
    token: Option<&[u8]>,
) -> Vec<u8> {
    let mut argument = Dict::new();
    argument.insert_str("id", Value::Bytes(id.to_vec().into()));
    if let Some(t) = target {
        // BEP 5 names the key by method: `find_node` searches for a `target`
        // node, while `get_peers` and `announce_peer` name an `info_hash`. A
        // real node answers a `get_peers` carrying `target` with an error.
        let key = match query {
            QueryType::GetPeers | QueryType::AnnouncePeer => "info_hash",
            _ => "target",
        };
        argument.insert_str(key, Value::Bytes(t.to_vec().into()));
    }
    if let Some(p) = port {
        argument.insert_int("port", Value::Int(i64::from(p)));
    }
    if let Some(tok) = token {
        argument.insert_str("token", Value::Bytes(tok.to_vec().into()));
    }

    let mut d = Dict::new();
    d.insert_str("t", Value::Bytes(transaction.to_vec().into()));
    d.insert_str("y", Value::Bytes(b"q".to_vec().into()));
    // This client answers queries with an error rather than serving the DHT,
    // so it marks itself read-only and nodes leave it out of their tables
    // (BEP 43).
    d.insert_int("ro", Value::Int(1));
    d.insert_str("q", Value::Bytes(query.as_str().as_bytes().to_vec().into()));
    argument.sort_keys();
    d.insert_str("a", Value::Dict(argument));
    // Keys in sorted order, as bencode requires (BEP 3, BEP 5).
    d.sort_keys();
    bencode::encode(&Value::Dict(d))
}

/// Build a response message.
pub fn encode_response(
    transaction: [u8; 2],
    id: &NodeId,
    nodes: &[CompactNode],
    values: &[CompactInfo],
) -> Vec<u8> {
    let mut d = Dict::new();
    d.insert_str("t", Value::Bytes(transaction.to_vec().into()));
    d.insert_str("y", Value::Bytes(b"r".to_vec().into()));
    d.insert_str("r", Value::Dict({
        let mut r = Dict::new();
        r.insert_str("id", Value::Bytes(id.to_vec().into()));
        if !nodes.is_empty() {
            let mut blob = Vec::with_capacity(nodes.len() * 26);
            for n in nodes {
                if let Some(bytes) = encode_compact_node(n) {
                    blob.extend_from_slice(&bytes);
                }
            }
            if !blob.is_empty() {
                r.insert_str("nodes", Value::Bytes(blob.into()));
            }
        }
        if !values.is_empty() {
            let list: Vec<Value<'_>> = values
                .iter()
                .filter_map(|v| match v {
                    CompactInfo::Peer(a) => {
                        let p = encode_compact_peer(*a);
                        (p[..4] != [0, 0, 0, 0]).then(|| Value::Bytes(p.to_vec().into()))
                    }
                    CompactInfo::Token(_) => None,
                })
                .collect();
            if !list.is_empty() {
                r.insert_str("values", Value::List(list));
            }
            // The token goes at `r.token`, not in `values` (BEP 5).
            if let Some(t) = values.iter().find_map(|v| match v {
                CompactInfo::Token(t) => Some(t),
                CompactInfo::Peer(_) => None,
            }) {
                r.insert_str("token", Value::Bytes(t.as_bytes().to_vec().into()));
            }
        }
        r.sort_keys();
        r
    }));
    d.sort_keys();
    bencode::encode(&Value::Dict(d))
}

/// Build an error response.
pub fn encode_error(transaction: [u8; 2], code: i64, message: &str) -> Vec<u8> {
    let mut d = Dict::new();
    // BEP 5: the error is a list of the code and the message.
    d.insert_str(
        "e",
        Value::List(vec![
            Value::Int(code),
            Value::Bytes(message.as_bytes().to_vec().into()),
        ]),
    );
    d.insert_str("t", Value::Bytes(transaction.to_vec().into()));
    d.insert_str("y", Value::Bytes(b"e".to_vec().into()));
    bencode::encode(&Value::Dict(d))
}

/// A query for a node this client wants to send.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQuery {
    pub target: NodeId,
    pub transaction: [u8; 2],
    pub kind: QueryKind,
}

/// What a pending query wants, beyond the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    /// Find the nodes closest to the target.
    FindNode,
    /// Look for peers sharing the target, which is an info hash.
    GetPeers,
    /// Register this client's port for the target.
    Announce { port: u16 },
    /// Ask for the closest nodes, for bootstrapping.
    GetNodes,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn id(n: u8) -> NodeId {
        [n; 20]
    }

    #[test]
    fn a_ping_round_trips() {
        let q = encode_query([1, 2], QueryType::Ping, &id(0xAA), None, None, None);
        let decoded = decode(&q).unwrap();
        assert_eq!(
            decoded,
            Message::Query {
                transaction: [1, 2],
                query: QueryType::Ping,
                id: Some(id(0xAA)),
                target: None,
                port: None,
                token: None,
            }
        );
    }

    #[test]
    fn a_get_peers_query_carries_the_target() {
        let target = id(0x11);
        let q = encode_query([3, 4], QueryType::GetPeers, &id(0xBB), Some(&target), None, None);
        match decode(&q).unwrap() {
            Message::Query {
                transaction,
                query,
                target: t,
                ..
            } => {
                assert_eq!(transaction, [3, 4]);
                assert_eq!(query, QueryType::GetPeers);
                assert_eq!(t, Some(target));
            }
            other => panic!("expected a query, got {other:?}"),
        }
    }

    #[test]
    fn an_announce_carries_a_port_and_token() {
        let target = id(0x22);
        let q = encode_query(
            [5, 6],
            QueryType::AnnouncePeer,
            &id(0xCC),
            Some(&target),
            Some(6881),
            Some(b"tok"),
        );
        match decode(&q).unwrap() {
            Message::Query { port, token, .. } => {
                assert_eq!(port, Some(6881));
                assert_eq!(token.as_deref(), Some("tok"));
            }
            other => panic!("expected a query, got {other:?}"),
        }
    }

    #[test]
    fn a_response_round_trips_nodes() {
        let nodes = vec![
            CompactNode {
                id: id(0x01),
                addr: PeerAddr::new(Ipv4Addr::new(1, 2, 3, 4), 6881),
            },
            CompactNode {
                id: id(0x02),
                addr: PeerAddr::new(Ipv4Addr::new(5, 6, 7, 8), 51413),
            },
        ];
        let msg = encode_response([7, 8], &id(0xDD), &nodes, &[]);
        match decode(&msg).unwrap() {
            Message::Response {
                transaction,
                id: responder,
                nodes: got,
                ..
            } => {
                assert_eq!(transaction, [7, 8]);
                assert_eq!(responder, Some(id(0xDD)));
                assert_eq!(got, nodes);
            }
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[test]
    fn a_response_round_trips_peers_and_tokens() {
        let values = vec![
            CompactInfo::Peer(PeerAddr::new(Ipv4Addr::new(9, 9, 9, 9), 1234)),
            CompactInfo::Token([0xAB; 16].into()),
        ];
        let msg = encode_response([9, 10], &id(0xEE), &[], &values);
        match decode(&msg).unwrap() {
            Message::Response { values: got, .. } => {
                assert_eq!(got, values);
            }
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[test]
    fn a_query_is_canonical_bencode() {
        // Keys sorted at every level, and BEP 5's argument names.
        let q = encode_query([1, 2], QueryType::GetPeers, &id(0xAB), Some(&id(0xCD)), None, None);
        let text = String::from_utf8_lossy(&q);
        let a = text.find("1:ad").unwrap();
        let qk = text.find("1:q9:get_peers").unwrap();
        let ro = text.find("2:roi1e").unwrap();
        let t = text.find("1:t2:").unwrap();
        let y = text.find("1:y1:q").unwrap();
        assert!(a < qk && qk < ro && ro < t && t < y, "top-level keys are sorted: {text}");
        assert!(text.contains("9:info_hash20:"), "get_peers names an info_hash");
        assert!(text.find("2:id20:").unwrap() < text.find("9:info_hash").unwrap());
    }

    #[test]
    fn a_real_nodes_error_list_decodes() {
        // What a real node sends for an unknown method (BEP 5).
        let raw = b"d1:eli204e14:Method Unknowne1:t2:ab1:y1:ee";
        match decode(raw).unwrap() {
            Message::Error { code, message, .. } => {
                assert_eq!(code, 204);
                assert_eq!(message, "Method Unknown");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn an_error_round_trips() {
        let msg = encode_error([11, 12], 203, "malformed packet");
        match decode(&msg).unwrap() {
            Message::Error {
                transaction,
                code,
                message,
            } => {
                assert_eq!(transaction, [11, 12]);
                assert_eq!(code, 203);
                assert_eq!(message, "malformed packet");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn a_transaction_must_be_two_bytes() {
        let mut d = Dict::new();
        d.insert_str("t", Value::Bytes(b"abc".to_vec().into()));
        d.insert_str("y", Value::Bytes(b"q".to_vec().into()));
        d.insert_str("q", Value::Bytes(b"ping".to_vec().into()));
        let raw = bencode::encode(&Value::Dict(d));
        assert_eq!(decode(&raw), Err(ProtocolError::BadTransaction));
    }

    #[test]
    fn a_short_node_id_is_rejected() {
        let mut arg = Dict::new();
        arg.insert_str("id", Value::Bytes(b"short".to_vec().into()));
        let mut d = Dict::new();
        d.insert_str("t", Value::Bytes(vec![1, 2].into()));
        d.insert_str("y", Value::Bytes(b"q".to_vec().into()));
        d.insert_str("q", Value::Bytes(b"ping".to_vec().into()));
        d.insert_str("a", Value::Dict(arg));
        let raw = bencode::encode(&Value::Dict(d));
        assert_eq!(decode(&raw), Err(ProtocolError::BadNodeId));
    }

    #[test]
    fn a_malformed_node_list_is_rejected() {
        // 25 bytes is not a whole number of 26-byte nodes.
        let mut r = Dict::new();
        r.insert_str("id", Value::Bytes(id(1).to_vec().into()));
        r.insert_str("nodes", Value::Bytes(vec![0u8; 25].into()));
        let mut d = Dict::new();
        d.insert_str("t", Value::Bytes(vec![1, 2].into()));
        d.insert_str("y", Value::Bytes(b"r".to_vec().into()));
        d.insert_str("r", Value::Dict(r));
        let raw = bencode::encode(&Value::Dict(d));
        assert!(matches!(
            decode(&raw),
            Err(ProtocolError::BadArgument("nodes"))
        ));
    }

    #[test]
    fn a_response_without_the_r_dictionary_is_rejected() {
        let mut d = Dict::new();
        d.insert_str("t", Value::Bytes(vec![1, 2].into()));
        d.insert_str("y", Value::Bytes(b"r".to_vec().into()));
        let raw = bencode::encode(&Value::Dict(d));
        assert_eq!(decode(&raw), Err(ProtocolError::Missing("r")));
    }

    #[test]
    fn an_unknown_type_is_rejected() {
        let mut d = Dict::new();
        d.insert_str("t", Value::Bytes(vec![1, 2].into()));
        d.insert_str("y", Value::Bytes(b"z".to_vec().into()));
        let raw = bencode::encode(&Value::Dict(d));
        assert!(matches!(decode(&raw), Err(ProtocolError::BadType(_))));
    }

    #[test]
    fn an_oversized_message_is_refused_before_parsing() {
        // NFR-25 / NFR-26: a hostile datagram must not be parsed or allocated.
        let big = vec![b'd'; MAX_MESSAGE_BYTES + 1];
        assert!(decode(&big).is_err());
    }

    #[test]
    fn a_zero_port_peer_is_skipped() {
        assert!(decode_compact_peer(&[1, 2, 3, 4, 0, 0]).is_none());
    }

    #[test]
    fn compact_peer_round_trips() {
        let addr = PeerAddr::new(Ipv4Addr::new(203, 0, 113, 7), 51413);
        let bytes = encode_compact_peer(addr);
        assert_eq!(decode_compact_peer(&bytes), Some(addr));
    }

    #[test]
    fn an_ipv6_node_has_no_compact_form() {
        let node = CompactNode {
            id: id(1),
            addr: PeerAddr::from_socket("[2001:db8::1]:6881".parse().unwrap()),
        };
        assert!(encode_compact_node(&node).is_none());
    }
}
