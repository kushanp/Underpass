//! Peers that send data failing its hash are found and banned
//! (PLAN-banning.md).
//!
//! The engine tests drive blocks in from two registered peers, so who sent
//! what is exact. The session test runs real connections over loopback: a
//! seeder serving corrupt data is banned, cut off, not dialled again and
//! refused when it dials in, and an honest seeder then finishes the job.
//! Bans are by address, so the honest seeder is reached as 127.0.0.2.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::reputation::BanReason;
use underpass_engine::{BlockOutcome, Session, SessionConfig, TorrentEngine, BLOCK_SIZE};
use underpass_wire::build_handshake;

/// Four blocks a piece, so a piece can have several senders.
const PIECE_LEN: u32 = 4 * BLOCK_SIZE;
const PIECES: u32 = 4;
const INFO_HASH: [u8; 20] = [0x6B; 20];

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("underpass-ban-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn payload() -> Vec<u8> {
    (0..PIECE_LEN * PIECES).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
}

fn geometry() -> Geometry {
    let len = u64::from(PIECE_LEN * PIECES);
    Geometry::new(PIECE_LEN, len, vec![FileSpec { relative: PathBuf::from("data.bin"), length: len, offset: 0 }])
}

fn engine(dir: &std::path::Path, data: &[u8]) -> (TorrentEngine, Arc<PieceStore>) {
    let geometry = geometry();
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).unwrap());
    let hashes = data.chunks(PIECE_LEN as usize).map(underpass_hash::hash_piece_v1).collect();
    let mut engine = TorrentEngine::new(store.clone(), &geometry, INFO_HASH, hashes, [0xAA; 20]);
    // Hashed inline, so each verdict is in when `route_block_from` returns.
    engine.set_disk(None);
    (engine, store)
}

/// A connected peer at `ip`, as the session registers one.
fn peer_at(engine: &mut TorrentEngine, ip: [u8; 4], id: u8) -> underpass_peer::PeerId {
    let mut peer = engine.new_connection();
    peer.accept_handshake(&build_handshake(INFO_HASH, [0; 8], [id; 20])).unwrap();
    let (peer, _) = engine.add_connection(peer);
    engine.set_peer_ip(peer, IpAddr::from(ip));
    peer
}

fn block(data: &[u8], piece: u32, index: u32) -> (u32, Vec<u8>) {
    let begin = index * BLOCK_SIZE;
    let start = (piece * PIECE_LEN + begin) as usize;
    (begin, data[start..start + BLOCK_SIZE as usize].to_vec())
}

#[test]
fn a_peer_that_sent_a_whole_bad_piece_is_banned() {
    let data = payload();
    let dir = scratch("sole");
    let (mut e, _store) = engine(&dir, &data);
    let bad = peer_at(&mut e, [10, 0, 0, 1], 1);
    let mut last = BlockOutcome::Accepted;
    for i in 0..4 {
        let (begin, mut bytes) = block(&data, 0, i);
        bytes[0] ^= 0xFF;
        last = e.route_block_from(Some(bad), 0, begin, &bytes);
    }
    assert_eq!(last, BlockOutcome::Rejected { piece: 0 });
    assert_eq!(e.take_bans(), vec![(IpAddr::from([10, 0, 0, 1]), BanReason::SoleSender)]);
    assert!(e.is_banned(IpAddr::from([10, 0, 0, 1])));
    assert_eq!(e.counters().peers_banned, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_passing_copy_shows_which_of_two_senders_was_bad() {
    let data = payload();
    let dir = scratch("smart");
    let (mut e, _store) = engine(&dir, &data);
    let honest = peer_at(&mut e, [10, 0, 0, 1], 1);
    let bad = peer_at(&mut e, [10, 0, 0, 2], 2);
    // Piece 1 arrives half from each; the bad peer's blocks are wrong.
    for i in 0..4 {
        let (begin, mut bytes) = block(&data, 1, i);
        let from = if i % 2 == 0 { honest } else { bad };
        if from == bad {
            bytes[7] ^= 1;
        }
        e.route_block_from(Some(from), 1, begin, &bytes);
    }
    assert_eq!(e.counters().pieces_rejected, 1);
    assert!(e.take_bans().is_empty(), "two senders: neither is proved yet");
    // Asked again, the honest peer sends it all, and it passes.
    for i in 0..4 {
        let (begin, bytes) = block(&data, 1, i);
        e.route_block_from(Some(honest), 1, begin, &bytes);
    }
    assert!(e.has_piece(1));
    assert_eq!(e.take_bans(), vec![(IpAddr::from([10, 0, 0, 2]), BanReason::Proved)]);
    assert!(!e.is_banned(IpAddr::from([10, 0, 0, 1])), "the honest sender is cleared");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nobody_is_blamed_for_blocks_with_no_known_sender() {
    let data = payload();
    let dir = scratch("unknown");
    let (mut e, _store) = engine(&dir, &data);
    for i in 0..4 {
        let (begin, mut bytes) = block(&data, 2, i);
        bytes[0] ^= 1;
        e.route_block(2, begin, &bytes);
    }
    assert_eq!(e.counters().pieces_rejected, 1);
    assert!(e.take_bans().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A seeder holding every piece. With `corrupt`, its file is spoiled after
/// the pieces were verified, so it serves data that fails its hash.
fn seeder(name: &str, data: &[u8], corrupt: bool, id: u8) -> (Session, Arc<PieceStore>, PathBuf, u16) {
    let dir = scratch(name);
    let (mut e, store) = engine(&dir, data);
    for piece in 0..PIECES {
        for i in 0..4 {
            let (begin, bytes) = block(data, piece, i);
            e.route_block(piece, begin, &bytes);
        }
        assert!(e.has_piece(piece));
    }
    if corrupt {
        store.close_all();
        let mut spoiled = data.to_vec();
        for piece in 0..PIECES as usize {
            spoiled[piece * PIECE_LEN as usize + 100] ^= 0x5A;
        }
        std::fs::write(dir.join("data.bin"), &spoiled).unwrap();
    }
    let mut session = Session::new(e, SessionConfig { listen_port: 0, ..Default::default() }, [id; 20]);
    let port = session.start_listening().unwrap();
    (session, store, dir, port)
}

fn connected(s: &Session) -> u32 {
    s.engine.progress().connected_peers
}

fn run(sessions: &mut [&mut Session], until: impl Fn(&[&mut Session]) -> bool, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline && !until(sessions) {
        for s in sessions.iter_mut() {
            s.tick(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_seeder_of_bad_data_is_banned_cut_off_and_refused() {
    let data = payload();
    let (mut bad, bad_store, bad_dir, bad_port) = seeder("bad-seed", &data, true, 0xB1);
    let bad_addr: SocketAddr = format!("127.0.0.1:{bad_port}").parse().unwrap();
    let leech_dir = scratch("leech");
    let (e, leech_store) = engine(&leech_dir, &data);
    let mut leecher = Session::new(e, SessionConfig { listen_port: 0, ..Default::default() }, [0xC1; 20]);
    let leech_port = leecher.start_listening().unwrap();
    leecher.add_known_peer(bad_addr);

    // Its first piece fails, and it sent all of it.
    run(&mut [&mut bad, &mut leecher], |s| s[1].engine.counters().peers_banned > 0, 20);
    assert_eq!(leecher.engine.counters().peers_banned, 1, "the bad seeder was banned");
    run(&mut [&mut bad, &mut leecher], |s| connected(s[1]) == 0, 5);
    assert_eq!(connected(&leecher), 0, "its connection was closed");
    assert!(!leecher.known_peers().contains(&bad_addr), "it is not dialled again");
    leecher.add_known_peer(bad_addr);
    assert!(!leecher.known_peers().contains(&bad_addr), "nor taken back from a peer source");

    // It dials in: refused before our handshake.
    bad.add_known_peer(format!("127.0.0.1:{leech_port}").parse().unwrap());
    run(&mut [&mut bad, &mut leecher], |_| false, 2);
    assert_eq!(connected(&leecher), 0, "a banned peer dialling in is refused");

    // An honest seeder at another address finishes the download.
    let (mut good, good_store, good_dir, good_port) = seeder("good-seed", &data, false, 0xB2);
    leecher.add_known_peer(format!("127.0.0.2:{good_port}").parse().unwrap());
    run(&mut [&mut bad, &mut good, &mut leecher], |s| s[2].engine.is_complete(), 20);
    assert!(leecher.engine.is_complete(), "{} of {PIECES} pieces", leecher.engine.completed_pieces());
    assert_eq!(leecher.engine.counters().peers_banned, 1, "the honest seeder was not banned");

    for s in [&mut bad, &mut good, &mut leecher] {
        s.close_all();
    }
    for store in [&bad_store, &good_store, &leech_store] {
        store.close_all();
    }
    assert!(std::fs::read(leech_dir.join("data.bin")).unwrap() == data);
    for dir in [&bad_dir, &good_dir, &leech_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
