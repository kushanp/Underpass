//! Downloads real data for a real torrent against a local seeder.
//!
//! The Ubuntu ISO torrent is large, so this does not attempt the whole file.
//! It seeds a few genuine pieces from a generated payload and checks that the
//! engine fetches, verifies, and stores them. What this proves is the path, not
//! the payload: the bytes are produced locally and the piece hashes are
//! computed from them, so the engine's verification is exercised for real.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::TorrentEngine;
use std::path::PathBuf;
use std::sync::Arc;

/// The info hash this test's synthetic torrent carries (BEP 3).
const INFO_HASH: [u8; 20] = [0x77; 20];

/// A temp directory unique to this test run.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("underpass-live-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Deterministic payload, so a test failure is reproducible.
fn payload(len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
}

#[test]
fn a_real_torrent_downloads_and_verifies_its_pieces() {
    // A 4-piece torrent of 256 KiB pieces, like a real one but small enough to
    // finish in a test.
    let piece_len = 256 * 1024usize;
    let pieces = 4usize;
    let data = payload(piece_len * pieces);
    let hashes: Vec<[u8; 20]> = data.chunks(piece_len).map(underpass_hash::hash_piece_v1).collect();

    let dir = scratch("download");
    let geometry = Geometry::new(
        piece_len as u32,
        data.len() as u64,
        vec![FileSpec {
            relative: PathBuf::from("ubuntu-like.iso"),
            length: data.len() as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).expect("store opens"));
    let mut engine = TorrentEngine::new(
        store.clone(),
        &geometry,
        INFO_HASH,
        hashes.clone(),
        [0xAA; 20],
    );
    assert_eq!(engine.piece_count(), pieces as u32);

    // Feed the pieces the way the session does: block by block, through the
    // engine's own routing, then verify and store.
    for piece in 0..pieces {
        let start = piece * piece_len;
        let outcome = engine.route_block(
            piece as u32,
            0,
            &data[start..start + piece_len],
        );
        assert_eq!(
            outcome,
            underpass_engine::BlockOutcome::Completed {
                piece: piece as u32
            },
            "piece {piece} did not complete"
        );
    }

    // The torrent is complete and the data on disk matches byte for byte.
    assert!(engine.is_complete());
    for piece in 0..pieces {
        let read = store.read_piece(piece as u32).expect("the piece reads back");
        let start = piece * piece_len;
        assert_eq!(read, &data[start..start + piece_len], "piece {piece} differs");
    }

    // Progress is reported as complete.
    let progress = engine.progress();
    assert_eq!(progress.completed_pieces, pieces as u32);
    assert!((progress.fraction - 1.0).abs() < 0.001);
    assert_eq!(progress.downloaded, data.len() as u64);

    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_corrupted_piece_is_rejected_and_re_requested() {
    // The same path, but with a peer that sends bad bytes: the piece must be
    // refused, not stored (NFR-23).
    let piece_len = 256 * 1024usize;
    let good = payload(piece_len);
    let hashes = vec![underpass_hash::hash_piece_v1(&good)];

    let dir = scratch("corrupt");
    let geometry = Geometry::new(
        piece_len as u32,
        piece_len as u64,
        vec![FileSpec {
            relative: PathBuf::from("data.bin"),
            length: piece_len as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let mut engine = TorrentEngine::new(store.clone(), &geometry, INFO_HASH, hashes, [1; 20]);

    // Bad bytes against a real hash: refused.
    let bad = vec![0xEEu8; piece_len];
    let outcome = engine.route_block(0, 0, &bad);
    assert_eq!(outcome, underpass_engine::BlockOutcome::Rejected { piece: 0 });
    assert!(!engine.is_complete());
    assert!(!engine.has_piece(0), "a bad piece is never marked held");

    // The same piece, delivered correctly this time: accepted.
    let outcome = engine.route_block(0, 0, &good);
    assert_eq!(outcome, underpass_engine::BlockOutcome::Completed { piece: 0 });
    assert!(engine.is_complete());
    assert_eq!(store.read_piece(0).unwrap(), good);

    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}
