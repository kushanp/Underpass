//! The disk worker seen from the engine (PLAN-architecture.md A1): a whole
//! piece is handed over and stays pending until the answer, which may come
//! late, be a rejection, or be a disk fault.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use underpass_disk::{DiskWorker, FileSpec, Geometry, ManualDisk, PieceResult, PieceStore};
use underpass_engine::{BlockOutcome, TorrentEngine};
use underpass_wire::{bitfield, build_handshake, Message};

const PIECE_LEN: u32 = 16 * 1024;
const PIECES: u32 = 3;
const INFO_HASH: [u8; 20] = [0x66; 20];

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("underpass-diskw-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

struct Setup {
    engine: TorrentEngine,
    store: Arc<PieceStore>,
    payload: Vec<u8>,
    peer: u32,
    dir: PathBuf,
}

/// An engine for a three-piece torrent (one block a piece), with one
/// unchoked peer that has everything.
fn setup(name: &str) -> Setup {
    let size = (PIECE_LEN * PIECES) as usize;
    let payload: Vec<u8> = (0..size as u32).map(|i| (i % 241) as u8).collect();
    let hashes = payload.chunks(PIECE_LEN as usize).map(underpass_hash::hash_piece_v1).collect();
    let geometry = Geometry::new(
        PIECE_LEN,
        size as u64,
        vec![FileSpec { relative: "data.bin".into(), length: size as u64, offset: 0 }],
    );
    let dir = scratch(name);
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let mut engine = TorrentEngine::new(store.clone(), &geometry, INFO_HASH, hashes, [1; 20]);
    let mut peer = engine.new_connection();
    peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [2; 20])).unwrap();
    let (peer, _) = engine.add_connection(peer);
    engine.on_peer_message(peer, Message::Bitfield { bits: bitfield(PIECES, |_| true) });
    engine.on_peer_message(peer, Message::unchoke());
    Setup { engine, store, payload, peer, dir }
}

impl Setup {
    fn block(&self, piece: u32) -> Vec<u8> {
        self.payload[(piece * PIECE_LEN) as usize..][..PIECE_LEN as usize].to_vec()
    }

    fn deliver(&mut self, piece: u32, block: Vec<u8>) {
        self.engine.on_peer_message(self.peer, Message::Piece { index: piece, begin: 0, block });
    }

    fn requested(&mut self) -> Vec<u32> {
        self.engine
            .poll_requests()
            .into_iter()
            .filter_map(|(_, m)| match m {
                Message::Request { index, .. } => Some(index),
                _ => None,
            })
            .collect()
    }

    fn done(self) {
        self.store.close_all();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_piece_waits_for_a_late_answer_and_is_never_requested_twice() {
    let mut s = setup("late");
    let (client, disk) = ManualDisk::new();
    s.engine.set_disk(Some(client));
    assert_eq!(s.requested().len(), PIECES as usize, "every piece was asked for");

    s.deliver(0, s.block(0));
    assert!(!s.engine.has_piece(0), "not held until the worker answers");
    assert_eq!(s.engine.pending_pieces(), 1);
    assert!(s.engine.take_newly_completed().is_empty(), "not announced while pending");

    // Several passes while the worker is slow: piece 0 is not asked for again,
    // and a late endgame copy of its block is a duplicate.
    for _ in 0..3 {
        assert!(!s.requested().contains(&0), "a pending piece is not requested again");
        assert!(!s.engine.poll_disk());
    }
    assert_eq!(s.engine.route_block(0, 0, &s.block(0)), BlockOutcome::Duplicate);

    // The answer arrives: held, announced, but not yet durable.
    let job = disk.next_job().expect("the piece was handed over");
    assert_eq!(job.piece(), 0);
    let answer = disk.process(job);
    assert!(matches!(answer, PieceResult::Verified { piece: 0, .. }));
    disk.answer(answer);
    assert!(s.engine.poll_disk());
    assert!(s.engine.has_piece(0));
    assert_eq!(s.engine.pending_pieces(), 0);
    assert_eq!(s.engine.take_newly_completed(), vec![0]);
    assert_eq!(s.engine.counters().downloaded, u64::from(PIECE_LEN));
    // A kill here leaves the piece unrecorded: nothing is durable yet, so the
    // host has nothing to write to the database.
    assert!(s.engine.take_durable().is_empty());

    disk.answer(PieceResult::Durable { pieces: vec![0] });
    s.engine.poll_disk();
    assert_eq!(s.engine.take_durable(), vec![0]);
    s.done();
}

#[test]
fn a_rejected_piece_is_asked_for_again() {
    let mut s = setup("rejected");
    let (client, disk) = ManualDisk::new();
    s.engine.set_disk(Some(client));
    s.requested();

    let mut bad = s.block(1);
    bad[100] ^= 0xFF;
    s.deliver(1, bad);
    let answer = disk.process(disk.next_job().unwrap());
    assert_eq!(answer, PieceResult::Rejected { piece: 1, block_hashes: None });
    // Still pending until the answer is applied.
    assert!(!s.requested().contains(&1));
    disk.answer(answer);
    s.engine.poll_disk();
    assert!(!s.engine.has_piece(1));
    assert_eq!(s.engine.counters().pieces_rejected, 1);
    assert_eq!(s.engine.pending_pieces(), 0);
    assert!(s.requested().contains(&1), "a rejected piece is requested again");
    s.done();
}

#[test]
fn a_disk_fault_stops_the_torrent() {
    let mut s = setup("fault");
    let (client, disk) = ManualDisk::new();
    s.engine.set_disk(Some(client));
    s.requested();

    s.deliver(2, s.block(2));
    let job = disk.next_job().unwrap();
    drop(job);
    disk.answer(PieceResult::DiskFault { piece: 2, reason: "disk full: cannot write data.bin".into() });
    s.engine.poll_disk();
    assert!(!s.engine.has_piece(2));
    assert_eq!(s.engine.pending_pieces(), 0);
    let fault = s.engine.take_disk_fault().expect("the fault is reported");
    assert!(fault.starts_with("disk full"), "{fault}");
    s.done();
}

#[test]
fn an_answer_for_a_piece_that_is_not_pending_is_ignored() {
    let mut s = setup("stray");
    let (client, _disk) = ManualDisk::new();
    s.engine.set_disk(Some(client));
    let out = s.engine.on_piece_result(PieceResult::Verified { piece: 1, length: 1, unreconcilable: false, block_hashes: None });
    assert_eq!(out, BlockOutcome::Duplicate);
    assert!(!s.engine.has_piece(1));
    s.done();
}

#[test]
fn the_real_worker_writes_syncs_and_reports_durable() {
    let mut s = setup("worker");
    let worker = DiskWorker::spawn().unwrap();
    s.engine.set_disk(Some(worker.client()));
    s.requested();
    for piece in 0..PIECES {
        s.deliver(piece, s.block(piece));
    }
    assert!(s.engine.settle_disk(Duration::from_secs(10)), "the worker finished in time");
    assert!(s.engine.is_complete());
    let mut durable = s.engine.take_durable();
    durable.sort_unstable();
    assert_eq!(durable, vec![0, 1, 2]);
    assert_eq!(s.store.dirty_files(), 0, "everything written was synced");
    for piece in 0..PIECES {
        assert_eq!(s.store.read_piece(piece).unwrap(), s.block(piece));
    }
    drop(worker);
    s.done();
}

#[test]
fn without_a_worker_the_piece_is_done_inline() {
    let mut s = setup("inline");
    s.engine.set_disk(None);
    let out = s.engine.route_block(0, 0, &s.block(0));
    assert_eq!(out, BlockOutcome::Completed { piece: 0 });
    assert_eq!(s.engine.take_durable(), vec![0]);
    s.done();
}

#[test]
fn bytes_left_to_write_counts_the_wanted_pieces_not_held() {
    let mut s = setup("left");
    s.engine.set_disk(None);
    assert_eq!(s.engine.bytes_left_to_write(), u64::from(PIECE_LEN * PIECES));
    s.engine.route_block(1, 0, &s.block(1));
    assert_eq!(s.engine.bytes_left_to_write(), u64::from(PIECE_LEN * 2));
    assert!(s.engine.free_space().is_some_and(|free| free > 0));
    s.done();
}
