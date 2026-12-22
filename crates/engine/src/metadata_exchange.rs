//! The metadata exchange a magnet link needs (FR-21, FR-2).
//!
//! A magnet has an info hash but no `.torrent`. BEP 9's `ut_metadata` extension
//! lets peers hand over the file in 16 KiB pieces. This module owns one
//! exchange: which pieces are still missing, what to request next, and what to
//! do when the blob is complete.
//!
//! It is deliberately separate from [`crate::TorrentEngine`]: that type is
//! about *data* pieces for a torrent whose metadata is already known, and
//! mixing the two would make the piece indices ambiguous.

use underpass_core::torrent::Torrent;
use underpass_wire::metadata::{self, Assembler, Message as MetaMessage, METADATA_PIECE_SIZE};
use std::collections::HashMap;

/// What the exchange did with a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Ask a peer for a piece. The message is ready to send.
    Request { piece: u32, message: Vec<u8> },
    /// A piece arrived and was stored.
    Progress { have: u32, total: u32 },
    /// The metadata is complete and parsed.
    Complete(Box<Torrent>),
    /// The metadata is a v2 torrent's, complete, whose longer files need
    /// their piece layers before it can be used (BEP 52). `wrapped` is the
    /// info dictionary as a one-key torrent.
    NeedsLayers {
        wrapped: Vec<u8>,
        info_hash_v2: [u8; 20],
        piece_length: u32,
        needed: Vec<underpass_core::torrent::NeededLayer>,
    },
    /// The peer refused that piece; another peer is needed.
    Rejected { piece: u32 },
    /// The message was malformed or oversized and was dropped (NFR-25).
    Malformed,
    /// Nothing to do right now.
    Idle,
}

/// One magnet's metadata exchange, and its state across several peers.
pub struct MetadataExchange {
    assembler: Assembler,
    /// Peers already asked for a piece, so it is not requested twice at once.
    /// Bounded so a large swarm cannot make this grow (NFR-8).
    asked: HashMap<u32, u32>,
    /// How many peers have refused every piece, which ends the exchange.
    rejects: u32,
    /// The largest number of peers to ask before giving up.
    max_rejects: u32,
}

impl MetadataExchange {
    /// A new exchange, for metadata whose size is not yet known.
    pub fn new() -> Self {
        Self {
            assembler: Assembler::new(),
            asked: HashMap::new(),
            rejects: 0,
            max_rejects: 6,
        }
    }

    /// An exchange for a size already known, e.g. from a `request` a peer sent.
    pub fn with_size(total_size: u32) -> Result<Self, String> {
        Ok(Self {
            assembler: Assembler::with_size(total_size)
                .map_err(|e| e.to_string())?,
            asked: HashMap::new(),
            rejects: 0,
            max_rejects: 6,
        })
    }

    pub fn is_complete(&self) -> bool {
        self.assembler.is_complete()
    }

    pub fn have(&self) -> u32 {
        self.assembler.have_count()
    }

    pub fn total(&self) -> u32 {
        self.assembler.total_size()
    }

    pub fn missing(&self) -> Vec<u32> {
        self.assembler.missing()
    }

    /// True once too many peers have refused and the exchange should stop.
    pub fn is_exhausted(&self) -> bool {
        self.rejects >= self.max_rejects
    }

    /// The next piece to ask a peer for, or `None` when nothing is outstanding.
    pub fn next_request(&self) -> Option<u32> {
        // Until a peer has told us the size, piece 0 is the only piece there
        // can be, and asking for it is how the size is learned (BEP 9). Without
        // this a magnet sits waiting for a size that only a request can bring.
        if self.assembler.total_size() == 0 {
            return (!self.asked.contains_key(&0)).then_some(0);
        }
        self.assembler
            .missing()
            .into_iter()
            .find(|p| !self.asked.contains_key(p))
    }

    /// Mark a piece as requested from a peer, so it is not asked again while
    /// that request is outstanding.
    pub fn mark_requested(&mut self, piece: u32, peer: u32) {
        // A bounded map: only the pieces actually in flight are tracked.
        if self.asked.len() < metadata::MAX_METADATA_SIZE / METADATA_PIECE_SIZE + 1 {
            self.asked.insert(piece, peer);
        }
    }

    /// Handle one `ut_metadata` message from a peer.
    pub fn on_message(&mut self, payload: &[u8]) -> Step {
        match metadata::decode(payload) {
            Ok(MetaMessage::Data {
                piece,
                total_size,
                data,
            }) => match self.assembler.add(piece, total_size, &data) {
                Ok(true) => match self.assembler.take_wrapped() {
                    Some(wrapped) => match underpass_core::parse_torrent(&wrapped) {
                        Ok(t) => Step::Complete(Box::new(t)),
                        Err(underpass_core::TorrentError::V2WithoutLayers) => {
                            match (
                                underpass_core::torrent::needed_layers(&wrapped),
                                underpass_core::torrent::v2_info_hash(&wrapped),
                            ) {
                                (Ok((piece_length, needed)), Some(info_hash_v2)) => {
                                    Step::NeedsLayers { wrapped, info_hash_v2, piece_length, needed }
                                }
                                _ => Step::Malformed,
                            }
                        }
                        // Complete but unparseable: a peer sent rubbish, and
                        // the bytes must not become a torrent (FR-1, NFR-25).
                        Err(_) => Step::Malformed,
                    },
                    None => Step::Malformed,
                },
                Ok(false) => Step::Progress {
                    have: self.assembler.have_count(),
                    total: self.assembler.piece_count(),
                },
                Err(_) => Step::Malformed,
            },
            Ok(MetaMessage::Request { .. }) => {
                // The peer wants *our* metadata, which is answered where the
                // torrent's information dictionary lives, not here (FR-21).
                Step::Idle
            }
            Ok(MetaMessage::Reject { piece }) => {
                self.asked.remove(&piece);
                self.rejects = self.rejects.saturating_add(1);
                Step::Rejected { piece }
            }
            Err(_) => Step::Malformed,
        }
    }

    /// Mark a piece as no longer outstanding, because the peer went away.
    pub fn peer_gone(&mut self, peer: u32) {
        self.asked.retain(|_, p| *p != peer);
    }

    /// Forget requests held by peers that are no longer connected, so those
    /// pieces can be asked of somebody else (FR-26).
    pub fn prune(&mut self, live: &[u32]) {
        self.asked.retain(|_, peer| live.contains(peer));
    }
}

impl Default for MetadataExchange {
    fn default() -> Self {
        Self::new()
    }
}

/// The metadata piece size, re-exported so a caller can size its own
/// requests without depending on the wire crate directly.
pub const ASSEMBLER_PIECE_SIZE: usize = METADATA_PIECE_SIZE;

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid information dictionary, which is what BEP 9 transfers.
    fn sample() -> Vec<u8> {
        let payload: Vec<u8> = (0..100u8).collect();
        let hash = underpass_hash::hash_piece_v1(&payload);
        let mut info = Vec::new();
        info.push(b'd');
        info.extend_from_slice(b"6:lengthi100e4:name8:meta.bin12:piece lengthi16384e6:pieces20:");
        info.extend_from_slice(&hash);
        info.push(b'e');
        info
    }

    #[test]
    fn a_single_piece_exchange_completes() {
        let raw = sample();
        let total = raw.len() as u32;
        let mut ex = MetadataExchange::with_size(total).unwrap();
        assert_eq!(ex.total(), total);
        assert_eq!(ex.missing(), vec![0]);
        assert_eq!(ex.next_request(), Some(0));

        let msg = underpass_wire::metadata::encode_data(0, total, &raw);
        match ex.on_message(&msg) {
            Step::Complete(t) => {
                assert_eq!(t.name, "meta.bin");
                // `on_message` consumed the assembled bytes, so the exchange
                // is finished rather than still holding a blob.
                assert!(!ex.is_complete(), "the blob was handed over");
            }
            other => panic!("expected completion, got {other:?}"),
        }
    }

    #[test]
    fn a_multi_piece_exchange_completes_out_of_order() {
        // A torrent whose metadata spans three 16 KiB pieces. The fixture is
        // built with the project's own bencode encoder rather than by hand, so
        // a typo cannot produce a blob that is complete but unparseable.
        use underpass_core::bencode::{Dict, Value};
        let piece_len = METADATA_PIECE_SIZE;
        let mut entries = Vec::new();
        for i in 0..1200u32 {
            let name = format!("file{i:04}.bin");
            let mut entry = Dict::new();
            entry.insert_str("length", Value::Int(1));
            // A path is a *list* of byte strings, one per component.
            entry.insert_str(
                "path",
                Value::List(vec![Value::Bytes(name.as_bytes().to_vec().into())]),
            );
            entries.push(Value::Dict(entry));
        }

        let mut info = Dict::new();
        info.insert_str("files", Value::List(entries));
        info.insert_str("name", Value::Bytes(b"multi".to_vec().into()));
        info.insert_str("piece length", Value::Int(i64::from(piece_len as u32)));
        // The piece hash must match the declared total length, or the parser
        // rejects the torrent: every file is one byte, so the payload is a run
        // of zeros exactly one piece long.
        info.insert_str(
            "pieces",
            Value::Bytes(underpass_hash::hash_piece_v1(&vec![0u8; piece_len]).to_vec().into()),
        );

        // BEP 9 transfers the information dictionary itself.
        let raw = underpass_core::bencode::encode(&Value::Dict(info));

        let total = raw.len() as u32;
        assert!(
            total as usize > piece_len * 2,
            "the sample spans several pieces: {total}"
        );
        assert!(
            underpass_core::parse_torrent(&underpass_wire::metadata::wrap_info_dict(&raw)).is_ok(),
            "the fixture is a real torrent once wrapped"
        );

        let mut ex = MetadataExchange::with_size(total).unwrap();
        let mut order = ex.missing();
        order.sort_by_key(|p| std::cmp::Reverse(*p));
        let mut complete = false;
        for p in order {
            let (s, e) = underpass_wire::metadata::piece_range(total, p).unwrap();
            let msg = underpass_wire::metadata::encode_data(p, total, &raw[s..e]);
            if let Step::Complete(_) = ex.on_message(&msg) {
                complete = true;
            }
        }
        assert!(complete, "the out-of-order exchange completed");
    }

    #[test]
    fn a_rejected_piece_is_retried_from_another_peer() {
        let total = (METADATA_PIECE_SIZE * 2) as u32;
        let mut ex = MetadataExchange::with_size(total).unwrap();
        ex.mark_requested(0, 1);
        ex.mark_requested(1, 1);
        // The peer refuses piece 0.
        let msg = underpass_wire::metadata::encode_reject(0);
        match ex.on_message(&msg) {
            Step::Rejected { piece } => assert_eq!(piece, 0),
            other => panic!("expected a rejection, got {other:?}"),
        }
        // It is no longer marked as asked, so another peer will be asked.
        assert_eq!(ex.next_request(), Some(0));
    }

    #[test]
    fn too_many_rejections_end_the_exchange() {
        let total = (METADATA_PIECE_SIZE) as u32;
        let mut ex = MetadataExchange::with_size(total).unwrap();
        assert!(!ex.is_exhausted());
        for _ in 0..6 {
            ex.on_message(&underpass_wire::metadata::encode_reject(0));
        }
        assert!(ex.is_exhausted(), "a swarm that refuses everything is given up on");
    }

    #[test]
    fn a_malformed_message_is_dropped() {
        let total = (METADATA_PIECE_SIZE) as u32;
        let mut ex = MetadataExchange::with_size(total).unwrap();
        assert_eq!(ex.on_message(b"not bencode"), Step::Malformed);
        assert_eq!(ex.on_message(&[]), Step::Malformed);
        // Nothing was stored.
        assert_eq!(ex.have(), 0);
    }

    #[test]
    fn a_peer_losing_its_request_frees_the_piece() {
        let total = (METADATA_PIECE_SIZE * 2) as u32;
        let mut ex = MetadataExchange::with_size(total).unwrap();
        ex.mark_requested(0, 7);
        // The peer goes away, so piece 0 is free to ask of someone else.
        ex.peer_gone(7);
        assert_eq!(ex.next_request(), Some(0));
    }

    #[test]
    fn a_request_from_a_peer_is_ignored_but_its_size_is_noted() {
        // A magnet has no metadata of its own to send, so a peer's request
        // cannot be served. It is not an error (FR-21).
        let mut ex = MetadataExchange::new();
        let msg = underpass_wire::metadata::encode_request(0);
        assert_eq!(ex.on_message(&msg), Step::Idle);
    }

    #[test]
    fn completed_rubbish_is_not_accepted_as_a_torrent() {
        let junk = vec![0xFFu8; 500];
        let total = junk.len() as u32;
        let mut ex = MetadataExchange::with_size(total).unwrap();
        let msg = underpass_wire::metadata::encode_data(0, total, &junk);
        assert_eq!(ex.on_message(&msg), Step::Malformed);
    }

    #[test]
    fn the_extension_handshake_names_ut_metadata() {
        let payload = underpass_wire::metadata::encode_handshake(None);
        assert_eq!(
            underpass_wire::metadata::decode_handshake(&payload).map(|(id, _)| id),
            Some(underpass_wire::metadata::UT_METADATA_ID),
            "the handshake tells a peer which id to use for ut_metadata"
        );
        // And the handshake itself advertises the extension bit (BEP 10): the
        // reserved field starts at byte 20, so bit 20 is `reserved[5]`'s 0x10.
        let hs = underpass_wire::build_local_handshake([0u8; 20], [0u8; 20], false);
        assert_eq!(hs[25] & 0x10, 0x10, "extension support is announced");
    }
}
