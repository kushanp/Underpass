//! A magnet's metadata resolved from a peer (FR-21, AC-11).
//!
//! The test stands up a seeder that answers `ut_metadata` requests the way a
//! real peer does, and drives the exchange the way the engine does: ask for a
//! piece, receive it, and rebuild the torrent when the last one lands.

use underpass_engine::metadata_exchange::{MetadataExchange, Step, ASSEMBLER_PIECE_SIZE};
use underpass_wire::metadata::{self, encode_data, piece_count, piece_range};

/// A seeder holding a torrent's metadata — the information dictionary, which
/// is what BEP 9 transfers — answering requests piece by piece.
struct Seeder {
    metadata: Vec<u8>,
    /// Pieces it has refused, so a test can exercise the reject path.
    refuse: Vec<u32>,
}

impl Seeder {
    fn new(metadata: Vec<u8>) -> Self {
        Self {
            metadata,
            refuse: Vec::new(),
        }
    }

    /// Answer a `request` the way BEP 9 specifies: `data` for a piece it has,
    /// `reject` for one it will not send.
    fn answer(&self, payload: &[u8]) -> Vec<u8> {
        match metadata::decode(payload).unwrap() {
            metadata::Message::Request { piece, .. } => {
                if self.refuse.contains(&piece) {
                    return metadata::encode_reject(piece);
                }
                let total = self.metadata.len() as u32;
                let (s, e) = piece_range(total, piece).expect("a piece in range");
                encode_data(piece, total, &self.metadata[s..e])
            }
            other => panic!("expected a request, got {other:?}"),
        }
    }
}

/// A valid information dictionary for a multi-file torrent, large enough to
/// span three metadata pieces.
fn multi_piece_metadata() -> Vec<u8> {
    use underpass_core::bencode::{Dict, Value};
    let mut entries = Vec::new();
    for i in 0..1200u32 {
        let name = format!("file{i:04}.bin");
        let mut entry = Dict::new();
        entry.insert_str("length", Value::Int(1));
        entry.insert_str(
            "path",
            Value::List(vec![Value::Bytes(name.into_bytes().into())]),
        );
        entries.push(Value::Dict(entry));
    }
    let mut info = Dict::new();
    info.insert_str("files", Value::List(entries));
    info.insert_str("name", Value::Bytes(b"big".to_vec().into()));
    info.insert_str(
        "piece length",
        Value::Int(ASSEMBLER_PIECE_SIZE as i64),
    );
    // One byte per file, so the payload is a run of zeros one piece long.
    info.insert_str(
        "pieces",
        Value::Bytes(
            underpass_hash::hash_piece_v1(&vec![0u8; ASSEMBLER_PIECE_SIZE])
                .to_vec()
                .into(),
        ),
    );
    underpass_core::bencode::encode(&Value::Dict(info))
}

#[test]
fn a_magnet_resolves_its_metadata_from_a_seeder() {
    let metadata = multi_piece_metadata();
    let total = metadata.len() as u32;
    let pieces = piece_count(total);
    assert!(
        pieces >= 3,
        "the fixture spans several metadata pieces: {pieces} (size {total})"
    );

    let seeder = Seeder::new(metadata.clone());
    let mut ex = MetadataExchange::with_size(total).expect("a known size");

    // The engine asks for the last piece first, as a real swarm often does.
    let mut order: Vec<u32> = ex.missing();
    order.sort_by_key(|p| std::cmp::Reverse(*p));
    let mut complete = false;
    for piece in order {
        // Ask the seeder.
        let request = metadata::encode_request(piece);
        ex.mark_requested(piece, 1);
        let reply = seeder.answer(&request);
        // The reply is a `ut_metadata` payload the exchange consumes.
        match ex.on_message(&reply) {
            Step::Complete(t) => {
                assert_eq!(t.name, "big", "the real torrent came back");
                // The torrent's own data pieces are unrelated to the metadata
                // pieces it travelled in: 1200 one-byte files make one piece.
                assert_eq!(t.piece_count, 1, "the torrent's data piece count");
                assert_eq!(t.files.len(), 1200, "every file survived");
                complete = true;
            }
            Step::Progress { have, total: t } => assert!(have < t),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(complete, "the exchange finished");
}

#[test]
fn a_seeder_that_refuses_a_piece_lets_another_peer_serve_it() {
    let metadata = multi_piece_metadata();
    let total = metadata.len() as u32;
    let first = piece_count(total) - 1;
    let mut refusing = Seeder::new(metadata.clone());
    refusing.refuse.push(first);
    let willing = Seeder::new(metadata.clone());

    let mut ex = MetadataExchange::with_size(total).unwrap();
    // The refusing peer is asked first and declines.
    ex.mark_requested(first, 1);
    let reply = refusing.answer(&metadata::encode_request(first));
    assert!(matches!(ex.on_message(&reply), Step::Rejected { .. }));
    // The piece is free again, so a different peer is asked.
    assert!(
        ex.next_request().is_some(),
        "another peer can serve the refused piece"
    );

    // A second peer serves everything, so the exchange completes.
    let mut complete = false;
    for _ in 0..(piece_count(total) + 1) {
        let Some(piece) = ex.next_request() else { break };
        ex.mark_requested(piece, 2);
        let reply = willing.answer(&metadata::encode_request(piece));
        if let Step::Complete(_) = ex.on_message(&reply) {
            complete = true;
        }
    }
    assert!(complete, "the willing peer completed the exchange");
}

#[test]
fn a_magnet_with_no_willing_peer_reports_an_error() {
    let total = (ASSEMBLER_PIECE_SIZE * 2) as u32;
    let mut ex = MetadataExchange::with_size(total).unwrap();
    // Every peer refuses every piece.
    for _ in 0..8 {
        ex.on_message(&metadata::encode_reject(0));
    }
    assert!(ex.is_exhausted(), "the magnet is given up on, not left hanging");
}

#[test]
fn a_peer_sending_rubbish_metadata_is_rejected() {
    let junk = vec![0xFFu8; ASSEMBLER_PIECE_SIZE];
    let total = junk.len() as u32;
    let mut ex = MetadataExchange::with_size(total).unwrap();
    let msg = encode_data(0, total, &junk);
    assert_eq!(ex.on_message(&msg), Step::Malformed);
    // And a second piece of rubbish is refused the same way.
    let msg2 = encode_data(1, total, &[0xEEu8; 16]);
    assert_eq!(ex.on_message(&msg2), Step::Malformed);
}

#[test]
fn the_extension_id_is_the_bep9_value() {
    // BEP 10 assigns ut_metadata the id 1.
    assert_eq!(underpass_wire::metadata::UT_METADATA_ID, 1);
}
