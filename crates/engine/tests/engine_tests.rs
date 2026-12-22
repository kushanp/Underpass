//! Engine tests: block routing, verification, completion, budget refusal, and
//! a full two-engine download over real TCP sockets (AC-8, AC-12, NFR-23).

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{
    BlockOutcome, TorrentEngine, BLOCK_SIZE,
};
use underpass_wire::{bitfield, build_handshake, decode_body, encode_framed, Message};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const PIECE_LEN: u32 = 16 * 1024;
/// The info hash every fixture torrent carries, so the handshakes in these
/// tests name the torrent they are for (BEP 3).
const INFO_HASH: [u8; 20] = [0x77; 20];

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "underpass-engine-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A torrent of `pieces` pieces, plus the payload that fills it.
struct Fixture {
    geometry: Geometry,
    payload: Vec<u8>,
    hashes: Vec<[u8; 20]>,
}

fn fixture(pieces: u32) -> Fixture {
    let size = PIECE_LEN as usize * pieces as usize;
    let payload: Vec<u8> = (0..size as u32).map(|i| (i % 251) as u8).collect();
    let hashes = payload
        .chunks(PIECE_LEN as usize)
        .map(underpass_hash::hash_piece_v1)
        .collect();
    let geometry = Geometry::new(
        PIECE_LEN,
        payload.len() as u64,
        vec![FileSpec {
            relative: PathBuf::from("data.bin"),
            length: payload.len() as u64,
            offset: 0,
        }],
    );
    Fixture {
        geometry,
        payload,
        hashes,
    }
}

fn engine_for(fx: &Fixture, dir: &std::path::Path) -> Arc<PieceStore> {
    let store = Arc::new(
        PieceStore::new(dir.to_path_buf(), fx.geometry.clone()).expect("store opens"),
    );
    let _ = store;
    store
}

// ---- block routing ----------------------------------------------------

#[test]
fn a_full_piece_is_verified_and_written() {
    let fx = fixture(2);
    let dir = scratch("full-piece");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);

    let block = &fx.payload[0..PIECE_LEN as usize];
    let out = e.route_block(0, 0, block);
    assert_eq!(out, BlockOutcome::Completed { piece: 0 });
    assert!(e.has_piece(0));
    assert_eq!(e.completed_pieces(), 1);
    assert_eq!(e.counters().downloaded, PIECE_LEN as u64);

    // The bytes are on disk, byte for byte.
    assert_eq!(store.read_piece(0).unwrap(), block);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_partial_piece_is_not_written_until_complete() {
    // A 32 KiB piece holds two 16 KiB blocks, so the first alone must not
    // complete it. This exercises the multi-block path the seeder also uses.
    let piece_len = 32 * 1024;
    let geometry = Geometry::new(
        piece_len,
        piece_len as u64 * 2,
        vec![FileSpec {
            relative: PathBuf::from("data.bin"),
            length: piece_len as u64 * 2,
            offset: 0,
        }],
    );
    let size = piece_len as usize * 2;
    let payload: Vec<u8> = (0..size as u32).map(|i| (i % 251) as u8).collect();
    let hashes = vec![
        underpass_hash::hash_piece_v1(&payload[0..piece_len as usize]),
        underpass_hash::hash_piece_v1(&payload[piece_len as usize..]),
    ];
    let dir = scratch("partial");
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let mut e = TorrentEngine::new(store.clone(), &geometry, INFO_HASH, hashes, [1; 20]);

    let mut peer = e.new_connection();
    peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [2; 20])).unwrap();
    let (peer_id, _) = e.add_connection(peer);
    e.on_peer_message(peer_id, Message::Bitfield { bits: bitfield(2, |piece| piece == 0) });
    e.on_peer_message(peer_id, Message::unchoke());
    let requests = e.poll_requests();
    assert_eq!(requests.len(), 2, "the peer was asked for both blocks of piece zero");

    // First block only: the piece stays incomplete and unwritten.
    e.on_peer_message(peer_id, Message::Piece {
        index: 0,
        begin: 0,
        block: payload[..BLOCK_SIZE as usize].to_vec(),
    });
    assert_eq!(e.counters().received, u64::from(BLOCK_SIZE));
    assert_eq!(e.counters().downloaded, 0);
    assert!(!e.has_piece(0));
    assert_eq!(e.assembling_count(), 1);
    // Nothing is on disk yet, because the piece has not been committed.
    assert!(store.read_piece(0).unwrap().iter().all(|b| *b == 0));

    // Second block completes it.
    e.on_peer_message(peer_id, Message::Piece {
        index: 0,
        begin: BLOCK_SIZE,
        block: payload[BLOCK_SIZE as usize..piece_len as usize].to_vec(),
    });
    assert_eq!(e.counters().received, u64::from(piece_len));
    assert_eq!(e.counters().downloaded, u64::from(piece_len));
    assert!(e.has_piece(0));
    assert_eq!(store.read_piece(0).unwrap(), &payload[0..piece_len as usize]);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_short_block_mid_piece_is_malformed() {
    // A block that is neither the full size nor the piece's final block is a
    // protocol violation: accepting it would leave holes that can never verify.
    let fx = fixture(2);
    let dir = scratch("short-block");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    let out = e.route_block(0, 0, &fx.payload[0..8 * 1024]);
    assert_eq!(out, BlockOutcome::Malformed, "a half-size first block is refused");
    assert!(!e.has_piece(0));
    assert_eq!(e.counters().malformed_dropped, 1);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_short_final_block_is_accepted() {
    // The final piece may be short, and its final block legitimately is too.
    let geometry = Geometry::new(
        PIECE_LEN,
        PIECE_LEN as u64 + 5_000,
        vec![FileSpec {
            relative: PathBuf::from("data.bin"),
            length: PIECE_LEN as u64 + 5_000,
            offset: 0,
        }],
    );
    let size = PIECE_LEN as usize + 5_000;
    let payload: Vec<u8> = (0..size as u32).map(|i| (i % 251) as u8).collect();
    let mut hashes = vec![underpass_hash::hash_piece_v1(&payload[0..PIECE_LEN as usize])];
    hashes.push(underpass_hash::hash_piece_v1(&payload[PIECE_LEN as usize..]));
    let dir = scratch("short-final");
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let mut e = TorrentEngine::new(store.clone(), &geometry, INFO_HASH, hashes, [1; 20]);

    // Piece 1 is 5_000 bytes: one short, final block.
    let out = e.route_block(1, 0, &payload[PIECE_LEN as usize..]);
    assert_eq!(out, BlockOutcome::Completed { piece: 1 }, "short final block ok");
    assert!(e.has_piece(1));
    assert_eq!(store.read_piece(1).unwrap(), &payload[PIECE_LEN as usize..]);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_hash_rejects_the_piece_for_retry() {
    let fx = fixture(1);
    let dir = scratch("bad-hash");
    let store = engine_for(&fx, &dir);
    // Feed valid bytes against a deliberately wrong hash.
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, vec![[0u8; 20]], [1; 20]);
    let out = e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    assert_eq!(out, BlockOutcome::Rejected { piece: 0 }, "bad hash rejected");
    assert!(!e.has_piece(0), "not held");
    assert_eq!(e.counters().pieces_rejected, 1);
    // The piece is re-requestable, not stuck.
    assert_eq!(e.assembling_count(), 0, "assembler discarded");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_wrong_piece_is_dropped_and_returned_to_the_selector() {
    let fx = fixture(1);
    let dir = scratch("wrong-piece");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    // Write a bad piece, then the good one: the second must be accepted.
    e.route_block(0, 0, &vec![0u8; PIECE_LEN as usize]);
    let out = e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    assert_eq!(out, BlockOutcome::Completed { piece: 0 }, "retry succeeds");
    assert!(e.has_piece(0));
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn blocks_for_a_piece_we_hold_are_ignored() {
    let fx = fixture(1);
    let dir = scratch("already-have");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    let out = e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    assert_eq!(out, BlockOutcome::AlreadyHave);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_block_past_the_end_is_malformed() {
    let fx = fixture(1);
    let dir = scratch("past-end");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    // A piece index beyond the torrent.
    let out = e.route_block(99, 0, &[0u8; 16]);
    assert_eq!(out, BlockOutcome::Malformed);
    assert_eq!(e.counters().malformed_dropped, 1);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_complete_torrent_stops_requesting() {
    let fx = fixture(2);
    let dir = scratch("complete");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    e.route_block(1, 0, &fx.payload[PIECE_LEN as usize..2 * PIECE_LEN as usize]);
    assert!(e.is_complete());
    assert_eq!(e.progress().fraction, 1.0);
    // No requests once complete.
    assert!(e.poll_requests().is_empty());
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Eight-piece windows: a plugin's piece policy, which outranks the order.
struct EarlyWindow;
impl underpass_plugin::PiecePolicy for EarlyWindow {
    fn priority(&self, piece: u32) -> i64 {
        i64::from(piece / 8)
    }
}

/// A torrent where the first eight pieces are common and the rest are rare.
fn common_then_rare(name: &str) -> (TorrentEngine, Arc<PieceStore>, PathBuf) {
    let fx = fixture(16);
    let dir = scratch(name);
    let store = engine_for(&fx, &dir);
    let mut engine = TorrentEngine::new(
        store.clone(),
        &fx.geometry,
        INFO_HASH,
        fx.hashes.clone(),
        [1; 20],
    );
    let attach = |engine: &mut TorrentEngine, id: u8, have: fn(u32) -> bool| {
        let mut peer = engine.new_connection();
        let _ = peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [id; 20]));
        let (peer_id, _) = engine.add_connection(peer);
        let _ = engine.on_peer_message(
            peer_id,
            Message::Bitfield {
                bits: bitfield(16, have),
            },
        );
        peer_id
    };
    let full = attach(&mut engine, 2, |_| true);
    let _ = attach(&mut engine, 3, |piece| piece < 8);
    let _ = attach(&mut engine, 4, |piece| piece < 8);
    // Only the peer that holds the rare pieces is allowed to send.
    let _ = engine.on_peer_message(full, Message::unchoke());
    (engine, store, dir)
}

fn first_requested(engine: &mut TorrentEngine) -> u32 {
    engine
        .poll_requests()
        .into_iter()
        .find_map(|(_, msg)| match msg {
            Message::Request { index, .. } => Some(index),
            _ => None,
        })
        .expect("the peer is asked for a block")
}

#[test]
fn selected_files_set_request_order_and_keep_boundary_data_out_of_skipped_files() {
    use underpass_core::FilePriority::{DoNotDownload, High, Low, Normal};

    let len = u64::from(PIECE_LEN);
    let mut fx = fixture(4);
    fx.geometry = Geometry::new(PIECE_LEN, 4 * len, vec![
        FileSpec { relative: "low.bin".into(), offset: 0, length: len + 7 },
        FileSpec { relative: "normal.bin".into(), offset: len + 7, length: len - 7 },
        FileSpec { relative: "skipped.bin".into(), offset: 2 * len, length: len + 7 },
        FileSpec { relative: "high.bin".into(), offset: 3 * len + 7, length: len - 7 },
    ]);
    let dir = scratch("file-selection");
    let cache = dir.join("cache");
    let root = dir.join("download");
    let priorities: Arc<[_]> = Arc::from([Low, Normal, DoNotDownload, High]);
    let store = Arc::new(
        PieceStore::new(root.clone(), fx.geometry.clone()).unwrap()
            .with_priorities(priorities.clone(), cache.clone()),
    );
    let mut engine = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    engine.set_piece_policy(Some(Arc::new(EarlyWindow)));
    let mut peer = engine.new_connection();
    peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [2; 20])).unwrap();
    let (id, _) = engine.add_connection(peer);
    engine.on_peer_message(id, Message::Bitfield { bits: bitfield(4, |_| true) });
    engine.on_peer_message(id, Message::unchoke());
    let blocks: Vec<_> = fx.payload.chunks(PIECE_LEN as usize).collect();
    // A shared piece follows its highest selected file, ahead of a piece
    // belonging only to the Low file even when the piece policy prefers it.
    for index in [3, 1, 0] {
        let requested: Vec<_> = engine.poll_requests_within(Some(len)).into_iter().filter_map(|(_, msg)| {
            match msg {
                Message::Request { index, .. } => Some(index),
                _ => None,
            }
        }).collect();
        assert_eq!(requested, [index]);
        engine.on_peer_message(id, Message::Piece { index, begin: 0, block: blocks[index as usize].to_vec() });
    }
    assert!(engine.is_complete());
    assert!(!engine.is_full_complete());
    assert_eq!(engine.progress().fraction, 1.0);
    assert!(!engine.has_piece(2));
    assert!(engine.poll_requests().iter().all(|(_, msg)| !matches!(msg, Message::Request { .. })));
    assert_eq!(std::fs::read(root.join("low.bin")).unwrap(), &fx.payload[..len as usize + 7]);
    assert_eq!(std::fs::read(root.join("normal.bin")).unwrap(), &blocks[1][7..]);
    assert_eq!(std::fs::read(root.join("high.bin")).unwrap(), &blocks[3][7..]);
    assert!(!root.join("skipped.bin").exists());

    store.close_all();
    let reopened = PieceStore::new(root, fx.geometry).unwrap().with_priorities(priorities, cache);
    assert_eq!(reopened.read_piece(3).unwrap(), blocks[3]);
    assert!(underpass_disk::reverify(&reopened, &[true, true, false, true], &underpass_hash::PieceHashes::v1_only(reopened.geometry().piece_length, fx.hashes.clone())).unwrap().is_empty());
    reopened.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_sequential_policy_asks_for_the_first_window_ahead_of_a_rarer_piece() {
    let (mut rarest, store, dir) = common_then_rare("rarest-order");
    assert_eq!(first_requested(&mut rarest), 8, "rarest first skips the common head");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);

    let (mut ordered, store, dir) = common_then_rare("sequential-order");
    ordered.set_piece_policy(Some(Arc::new(EarlyWindow)));
    assert_eq!(first_requested(&mut ordered), 0, "the first window is requested first");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_chosen_piece_order_and_random_options_reach_the_selector() {
    use underpass_core::picking::{ORDER_RAREST, ORDER_SEQUENTIAL};
    use underpass_core::PickerSettings;
    let builtin = underpass_select::strategy::builtin();
    let factory = |id| underpass_select::strategy::find(&builtin, id).unwrap().as_ref();
    let quiet = PickerSettings { random_first: 0, random_ties: false, ..PickerSettings::default() };

    let (mut ordered, store, dir) = common_then_rare("sequential-setting");
    let sequential = PickerSettings { order: ORDER_SEQUENTIAL.into(), sequential_window: 1, ..quiet.clone() };
    ordered.set_picking(factory(ORDER_SEQUENTIAL), &sequential, 7);
    assert_eq!(first_requested(&mut ordered), 0, "sequential starts at the head");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);

    let (mut rarest, store, dir) = common_then_rare("rarest-setting");
    rarest.set_picking(factory(ORDER_RAREST), &PickerSettings { exact_availability: true, ..quiet.clone() }, 7);
    assert_eq!(first_requested(&mut rarest), 8, "rarest first, exactly counted");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);

    // With every piece random at first, rarity no longer decides: across
    // seeds some first request lands in the common head.
    let common = (0..16u64).any(|seed| {
        let (mut random, store, dir) = common_then_rare(&format!("random-first-{seed}"));
        random.set_picking(factory(ORDER_RAREST), &PickerSettings { random_first: 4, ..quiet.clone() }, seed);
        let first = first_requested(&mut random);
        store.close_all();
        let _ = std::fs::remove_dir_all(&dir);
        first < 8
    });
    assert!(common, "random first pieces ignore rarity");
}

#[test]
fn first_and_last_pieces_come_first_then_the_order_decides() {
    use underpass_core::picking::ORDER_RAREST;
    use underpass_core::PickerSettings;
    let builtin = underpass_select::strategy::builtin();
    let rarest = underpass_select::strategy::find(&builtin, ORDER_RAREST).unwrap();
    let settings = PickerSettings { random_first: 0, random_ties: false, first_last: true, ..PickerSettings::default() };
    let (mut engine, store, dir) = common_then_rare("first-last");
    engine.set_picking(rarest.as_ref(), &settings, 1);
    let mut order = Vec::new();
    for (_, msg) in engine.poll_requests() {
        if let Message::Request { index, .. } = msg {
            if !order.contains(&index) {
                order.push(index);
            }
        }
    }
    // The one file's two ends (rarest first between them), then the rarest
    // of the rest.
    assert_eq!(&order[..3], &[15, 0, 8], "{order:?}");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn streaming_and_deadlines_beat_rarest_first() {
    use underpass_core::picking::ORDER_RAREST;
    use underpass_core::PickerSettings;
    let builtin = underpass_select::strategy::builtin();
    let rarest = underpass_select::strategy::find(&builtin, ORDER_RAREST).unwrap();
    let quiet = PickerSettings { random_first: 0, random_ties: false, ..PickerSettings::default() };

    let (mut engine, store, dir) = common_then_rare("stream");
    engine.set_picking(rarest.as_ref(), &PickerSettings { stream: true, read_ahead: 2, ..quiet.clone() }, 1);
    assert_eq!(first_requested(&mut engine), 0, "the playback position comes first");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);

    let (mut engine, store, dir) = common_then_rare("deadline");
    engine.set_picking(rarest.as_ref(), &quiet, 1);
    engine.set_piece_deadline(3, Some(std::time::Duration::from_secs(5)));
    assert_eq!(first_requested(&mut engine), 3, "the piece with a deadline");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn seeding_a_resumed_session_marks_pieces_held() {
    let fx = fixture(3);
    let dir = scratch("resumed");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.seed_have(&[true, true, false]);
    assert_eq!(e.completed_pieces(), 2);
    assert!(!e.is_complete());
    // The scheduler asks only for the missing piece.
    let mut peer = e.new_connection();
    let _ = peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [2; 20]));
    // The opening exchange shows the bitfield and our interest; the peer
    // stays choked until the choker gives it a slot (BEP 3).
    let (engine_peer, opening) = e.add_connection(peer);
    assert!(!opening.contains(&Message::unchoke()), "a new peer starts choked");
    assert!(opening.contains(&Message::interested()), "we say we are interested");
    assert!(e.poll_choking().is_empty(), "an uninterested peer gets no slot");
    let (replies, _) = e.on_peer_message(engine_peer, Message::interested());
    assert!(replies.is_empty(), "interest alone sends nothing");
    assert_eq!(
        e.poll_choking(),
        vec![(engine_peer, Message::unchoke())],
        "a free slot goes to the interested peer at once"
    );
    let (replies, _) = e.on_peer_message(
        engine_peer,
        Message::Bitfield { bits: bitfield(3, |_| true) },
    );
    let _ = replies;
    // A peer serves only once it has un-choked us (BEP 3), so the request
    // comes after its un-choke, not before.
    let (_, _) = e.on_peer_message(engine_peer, Message::unchoke());
    let requests = e.poll_requests();
    assert!(!requests.is_empty());
    for (_, msg) in &requests {
        if let Message::Request { index, .. } = msg {
            assert_eq!(*index, 2, "only the missing piece is requested");
        }
    }
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn progress_reports_bytes_and_fractions() {
    let fx = fixture(4);
    let dir = scratch("progress");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    let p = e.progress();
    assert_eq!(p.piece_count, 4);
    assert_eq!(p.completed_pieces, 1);
    assert!((p.fraction - 0.25).abs() < 0.01);
    assert!(!p.is_complete);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_block_serves_only_held_pieces() {
    let fx = fixture(2);
    let dir = scratch("read-block");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    // Not held yet: no upload.
    assert!(e.read_block(0, 0, BLOCK_SIZE).is_none());
    e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    // Now held: the block comes back from disk.
    let block = e.read_block(0, 0, BLOCK_SIZE).unwrap();
    assert_eq!(block, fx.payload[0..BLOCK_SIZE as usize]);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- a real two-engine download over TCP -----------------------------

#[tokio::test]
async fn two_engines_exchange_a_piece_over_tcp() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // A one-piece torrent, 32 KiB, so it is exactly two 16 KiB blocks.
    let fx = fixture(1);
    let dir = scratch("tcp");
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), fx.geometry.clone()).unwrap());

    let mut leecher = TorrentEngine::new(
        store.clone(),
        &fx.geometry,
        INFO_HASH,
        fx.hashes.clone(),
        [0xAA; 20],
    );

    // A seeder that speaks the wire directly, serving the payload.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = fx.payload.clone();
    let pieces = fx.hashes.clone();

    let seeder = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        // Handshake: 68 bytes, the info hash among them (BEP 3).
        let mut hs = [0u8; 68];
        sock.read_exact(&mut hs).await.unwrap();
        assert_eq!(&hs[28..48], &INFO_HASH, "the peer named this torrent");
        sock.write_all(&build_handshake(INFO_HASH, [0u8; 8], [0xBB; 20]))
            .await
            .unwrap();
        // We have the piece, we serve it, and we want data too.
        sock.write_all(&encode_framed(&Message::Bitfield { bits: bitfield(1, |_| true) }).unwrap())
            .await
            .unwrap();
        sock.write_all(&encode_framed(&Message::unchoke()).unwrap())
            .await
            .unwrap();
        sock.write_all(&encode_framed(&Message::interested()).unwrap())
            .await
            .unwrap();

        // Serve two block requests.
        let mut served = 0;
        let mut len_buf = [0u8; 4];
        while served < 2 {
            if sock.read_exact(&mut len_buf).await.is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf);
            if len == 0 {
                continue;
            }
            let mut body = vec![0u8; len as usize];
            if sock.read_exact(&mut body).await.is_err() {
                break;
            }
            let msg = decode_body(&body).unwrap();
            if let Message::Request { index, begin, length } = msg {
                let start = begin as usize;
                let end = (start + length as usize).min(payload.len());
                let block = payload[start..end].to_vec();
                let piece = Message::Piece { index, begin, block };
                sock.write_all(&encode_framed(&piece).unwrap()).await.unwrap();
                served += 1;
            }
        }
        pieces
    });

    // The leecher connects, handshakes, and pulls the piece.
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut peer = leecher.new_connection();
    sock.write_all(&peer.handshake()).await.unwrap();
    let mut hs = [0u8; 68];
    sock.read_exact(&mut hs).await.unwrap();
    peer.accept_handshake(&hs).unwrap();
    let (engine_peer, _opening) = leecher.add_connection(peer);

    // Read the seeder's opening exchange: bitfield, un-choke, interested.
    let mut len_buf = [0u8; 4];
    for _ in 0..3 {
        sock.read_exact(&mut len_buf).await.unwrap();
        let len = u32::from_be_bytes(len_buf);
        let mut body = vec![0u8; len as usize];
        sock.read_exact(&mut body).await.unwrap();
        let (replies, close) = leecher.on_peer_message(engine_peer, decode_body(&body).unwrap());
        assert!(close.is_none());
        for r in replies {
            sock.write_all(&encode_framed(&r).unwrap()).await.unwrap();
        }
    }

    // Ask for the piece. The scheduler issues one request at a time here, so
    // drive the loop: request, read the block, request the next.
    let mut assembled = 0;
    while !leecher.is_complete() && assembled < 4 {
        let requests = leecher.poll_requests();
        if requests.is_empty() {
            break;
        }
        for (_, msg) in requests {
            sock.write_all(&encode_framed(&msg).unwrap()).await.unwrap();
        }
        // Read whatever came back.
        match timeout_read(&mut sock, &mut len_buf).await {
            Ok((_len, body)) => {
                let (replies, close) =
                    leecher.on_peer_message(engine_peer, decode_body(&body).unwrap());
                assert!(close.is_none());
                for r in replies {
                    sock.write_all(&encode_framed(&r).unwrap()).await.unwrap();
                }
                assembled += 1;
            }
            Err(_) => break,
        }
    }

    assert!(leecher.is_complete(), "the piece should have downloaded");
    assert_eq!(leecher.completed_pieces(), 1);
    // Verify the on-disk bytes match the original payload.
    let on_disk = store.read_piece(0).unwrap();
    assert_eq!(on_disk, fx.payload, "downloaded data is byte-identical");
    assert_eq!(underpass_hash::hash_piece_v1(&on_disk), fx.hashes[0], "hash verifies");

    drop(sock);
    let _ = seeder.await.unwrap();
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Read one framed message with a short timeout; returns its length and body.
async fn timeout_read(
    sock: &mut tokio::net::TcpStream,
    len_buf: &mut [u8; 4],
) -> Result<(u32, Vec<u8>), ()> {
    use tokio::io::AsyncReadExt;
    let read = tokio::time::timeout(Duration::from_millis(500), sock.read_exact(len_buf)).await;
    if read.is_err() {
        return Err(());
    }
    let len = u32::from_be_bytes(*len_buf);
    if len == 0 {
        return Err(());
    }
    let mut body = vec![0u8; len as usize];
    match tokio::time::timeout(Duration::from_millis(500), sock.read_exact(&mut body)).await {
        Ok(Ok(_)) => Ok((len, body)),
        _ => Err(()),
    }
}




#[test]
fn a_reverify_that_finds_a_bad_piece_drops_it() {
    // A piece a re-verify rejects must be fetched again. `seed_have` only
    // adds, so applying a check with it left the bad piece held forever.
    let fx = fixture(3);
    let dir = scratch("reverified");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.seed_have(&[true, true, true]);
    assert!(e.is_complete());
    e.set_have_exact(&[true, false, true]);
    assert!(!e.is_complete(), "the torrent is no longer complete");
    assert!(!e.has_piece(1), "the bad piece is missing again");
    assert!(e.has_piece(0) && e.has_piece(2));
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_peers_requests_wait_as_coordinates_and_are_capped() {
    let fx = fixture(2);
    let dir = scratch("upload-queue");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    e.route_block(1, 0, &fx.payload[PIECE_LEN as usize..]);
    let mut peer = e.new_connection();
    let _ = peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [2; 20]));
    let (p, _) = e.add_connection(peer);
    let _ = e.on_peer_message(p, Message::interested());
    // The choker gives the interested peer a slot, so its requests count.
    assert!(e.poll_choking().contains(&(p, Message::unchoke())));

    // Three hundred small requests: only the first 250 are kept.
    for k in 0..300u32 {
        let _ = e.on_peer_message(p, Message::Request { index: 0, begin: k * 16, length: 16 });
    }
    // Withdraw the second; it is never served.
    let _ = e.on_peer_message(p, Message::Cancel { index: 0, begin: 16, length: 16 });
    let mut served = Vec::new();
    while let Some(msg) = e.next_upload(p) {
        match msg {
            Message::Piece { index, begin, block } => {
                assert_eq!(index, 0);
                assert_eq!(block, fx.payload[begin as usize..begin as usize + 16]);
                served.push(begin);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(served.len(), underpass_peer::MAX_QUEUED_UPLOADS - 1);
    assert!(!served.contains(&16), "a cancelled request is not served");
    assert_eq!(served[..3], [0, 32, 48], "in the order asked");
    assert!(!e.has_uploads(p));

    // Answered requests no longer count, so the peer may ask again.
    let _ = e.on_peer_message(p, Message::Request { index: 1, begin: 0, length: BLOCK_SIZE });
    assert!(e.has_uploads(p));
    assert!(e.next_upload(p).is_some());
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_choked_peers_requests_are_dropped_and_a_choke_clears_its_queue() {
    let fx = fixture(2);
    let dir = scratch("choked-requests");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.route_block(0, 0, &fx.payload[0..PIECE_LEN as usize]);
    let mut peer = e.new_connection();
    let _ = peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [2; 20]));
    let (p, _) = e.add_connection(peer);

    // Still choked: the request is ignored (BEP 3).
    let _ = e.on_peer_message(p, Message::Request { index: 0, begin: 0, length: BLOCK_SIZE });
    assert!(!e.has_uploads(p));

    let _ = e.on_peer_message(p, Message::interested());
    let _ = e.poll_choking();
    let _ = e.on_peer_message(p, Message::Request { index: 0, begin: 0, length: BLOCK_SIZE });
    assert!(e.has_uploads(p));
    // Choking it throws its waiting requests away.
    assert_eq!(e.set_choked(p, true), vec![Message::choke()]);
    assert!(!e.has_uploads(p));
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pieces `out` announces, in order.
fn haves(out: &[(u32, Message)], to: u32) -> Vec<u32> {
    out.iter()
        .filter(|(p, _)| *p == to)
        .filter_map(|(_, m)| match m {
            Message::Have { index } => Some(*index),
            _ => None,
        })
        .collect()
}

#[test]
fn super_seeding_shows_each_peer_a_few_pieces_and_more_as_they_spread() {
    use underpass_core::PickerSettings;
    const PIECES: u32 = 6;
    let fx = fixture(PIECES);
    let dir = scratch("super-seed");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    for piece in 0..PIECES as usize {
        e.route_block(piece as u32, 0, &fx.payload[piece * PIECE_LEN as usize..][..PIECE_LEN as usize]);
    }
    let builtin = underpass_select::strategy::builtin();
    let rarest = underpass_select::strategy::find(&builtin, "rarest").unwrap();
    e.set_picking(rarest.as_ref(), &PickerSettings { super_seed: true, ..PickerSettings::default() }, 1);
    assert!(e.super_seeding());

    let connect = |e: &mut TorrentEngine, id: u8| {
        let mut peer = e.new_connection();
        let _ = peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [id; 20]));
        let (p, opening) = e.add_connection(peer);
        assert!(
            !opening.iter().any(|m| matches!(m, Message::Bitfield { .. } | Message::HaveAll)),
            "a super-seeded peer is not told what we hold"
        );
        assert!(e.hides_pieces_from(p));
        p
    };
    let a = connect(&mut e, 2);
    assert!(e.poll_super_seed().is_empty(), "nothing is shown before its bitfield");
    let _ = e.on_peer_message(a, Message::Bitfield { bits: bitfield(PIECES, |_| false) });
    let shown_a = haves(&e.poll_super_seed(), a);
    assert_eq!(shown_a.len(), 2);
    assert!(e.poll_super_seed().is_empty(), "its offers stand until they spread");

    let b = connect(&mut e, 3);
    let _ = e.on_peer_message(b, Message::Bitfield { bits: bitfield(PIECES, |_| false) });
    let shown_b = haves(&e.poll_super_seed(), b);
    assert_eq!(shown_b.len(), 2);
    assert!(shown_b.iter().all(|p| !shown_a.contains(p)), "another peer is shown other pieces");

    // A piece it was not shown is not served.
    let _ = e.on_peer_message(a, Message::interested());
    let _ = e.poll_choking();
    let hidden = (0..PIECES).find(|p| !shown_a.contains(p)).unwrap();
    let _ = e.on_peer_message(a, Message::Request { index: hidden, begin: 0, length: BLOCK_SIZE });
    assert!(!e.has_uploads(a));
    let _ = e.on_peer_message(a, Message::Request { index: shown_a[0], begin: 0, length: BLOCK_SIZE });
    assert!(e.has_uploads(a));

    // When a shown piece turns up at a peer, its place goes to a new one.
    let _ = e.on_peer_message(b, Message::Have { index: shown_a[0] });
    let next = haves(&e.poll_super_seed(), a);
    assert_eq!(next.len(), 1);
    assert!(!shown_a.contains(&next[0]));

    // Turned off, the peers are told of everything they were not shown.
    e.set_picking(rarest.as_ref(), &PickerSettings::default(), 1);
    let out = e.poll_super_seed();
    assert_eq!(haves(&out, a).len() as u32, PIECES - 3);
    assert_eq!(haves(&out, b).len() as u32, PIECES - 2);
    assert!(!e.hides_pieces_from(a));
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_deleted_file_stops_the_next_piece_instead_of_recreating_it() {
    let fx = fixture(2);
    let dir = scratch("deleted-while-downloading");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    assert_eq!(
        e.route_block(0, 0, &fx.payload[..PIECE_LEN as usize]),
        BlockOutcome::Completed { piece: 0 },
    );
    store.close_all();
    std::fs::remove_file(dir.join("data.bin")).unwrap();

    assert_eq!(
        e.route_block(1, 0, &fx.payload[PIECE_LEN as usize..]),
        BlockOutcome::DiskFault,
    );
    assert!(!e.has_piece(1));
    let fault = e.take_disk_fault().expect("the deletion is recorded");
    assert!(fault.contains("file is missing"), "{fault}");
    assert!(!dir.join("data.bin").exists(), "the deleted file is not recreated");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_deleted_seed_is_not_uploaded_as_zeros() {
    let fx = fixture(1);
    let dir = scratch("deleted-while-seeding");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.route_block(0, 0, &fx.payload);
    store.close_all();
    std::fs::remove_file(dir.join("data.bin")).unwrap();
    e.seed_have(&[true]);

    assert!(e.read_block(0, 0, BLOCK_SIZE).is_none());
    let fault = e.take_disk_fault().expect("the deletion is recorded");
    assert!(fault.contains("file is missing"), "{fault}");
    assert!(e.read_block(0, 0, BLOCK_SIZE).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rejected_write_is_a_disk_fault() {
    let fx = fixture(2);
    let dir = scratch("read-only-file");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    assert_eq!(
        e.route_block(0, 0, &fx.payload[..PIECE_LEN as usize]),
        BlockOutcome::Completed { piece: 0 },
    );
    store.close_all();
    let path = dir.join("data.bin");
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();

    assert_eq!(
        e.route_block(1, 0, &fx.payload[PIECE_LEN as usize..]),
        BlockOutcome::DiskFault,
    );
    assert!(!e.has_piece(1));
    let fault = e.take_disk_fault().expect("the write failure is recorded");
    assert!(fault.contains("i/o error"), "{fault}");

    // Clear the bit set above so the temp directory can be removed. On Windows
    // that is the read-only attribute; the file is deleted immediately after.
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_reports_a_missing_download_folder() {
    let fx = fixture(1);
    let dir = scratch("deleted-folder");
    let store = engine_for(&fx, &dir);
    let mut e = TorrentEngine::new(store.clone(), &fx.geometry, INFO_HASH, fx.hashes.clone(), [1; 20]);
    e.seed_have(&[true]);
    store.close_all();
    std::fs::remove_dir_all(&dir).unwrap();
    let err = e.probe_all_stored_data().unwrap_err();
    assert!(err.contains("download folder is missing"), "{err}");
}
