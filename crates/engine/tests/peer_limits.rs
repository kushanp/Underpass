//! Limits on what one address may do, over real loopback connections
//! (PLAN-safety.md S2, S6).
//!
//! Loopback is normally exempt from the per-address limits; this binary
//! holds it to them, so every seeder at 127.0.0.1 counts as one address.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig, TorrentEngine, BLOCK_SIZE};
use underpass_wire::build_handshake;

const PIECE_LEN: u32 = 4 * BLOCK_SIZE;
const PIECES: u32 = 4;
const INFO_HASH: [u8; 20] = [0x5C; 20];

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("underpass-limits-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn payload() -> Vec<u8> {
    (0..PIECE_LEN * PIECES).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect()
}

fn engine(dir: &std::path::Path, data: &[u8]) -> (TorrentEngine, Arc<PieceStore>) {
    let len = u64::from(PIECE_LEN * PIECES);
    let geometry = Geometry::new(PIECE_LEN, len, vec![FileSpec { relative: PathBuf::from("data.bin"), length: len, offset: 0 }]);
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).unwrap());
    let hashes = data.chunks(PIECE_LEN as usize).map(underpass_hash::hash_piece_v1).collect();
    let mut engine = TorrentEngine::new(store.clone(), &geometry, INFO_HASH, hashes, [0xAA; 20]);
    engine.set_disk(None);
    (engine, store)
}

fn session(name: &str, data: &[u8], seed: bool, id: u8) -> (Session, Arc<PieceStore>, PathBuf, u16) {
    let dir = scratch(name);
    let (mut e, store) = engine(&dir, data);
    if seed {
        for piece in 0..PIECES {
            let start = (piece * PIECE_LEN) as usize;
            for begin in (0..PIECE_LEN).step_by(BLOCK_SIZE as usize) {
                let at = start + begin as usize;
                e.route_block(piece, begin, &data[at..at + BLOCK_SIZE as usize]);
            }
        }
    }
    let mut s = Session::new(e, SessionConfig { listen_port: 0, ..Default::default() }, [id; 20]);
    let port = s.start_listening().unwrap();
    (s, store, dir, port)
}

fn run(sessions: &mut [&mut Session], secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        for s in sessions.iter_mut() {
            s.tick(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn one_address_holds_only_so_many_connections_to_a_torrent() {
    underpass_engine::guard::set_limit_loopback(true);
    let limit = underpass_engine::guard::conns_per_ip() as u32;
    let data = payload();
    let mut seeders: Vec<_> = (0..limit + 2).map(|i| session(&format!("seed{i}"), &data, true, 0xB0 + i as u8)).collect();
    let (mut leecher, leech_store, leech_dir, _) = session("leech", &data, false, 0xC0);
    for (_, _, _, port) in &seeders {
        leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());
    }
    {
        let mut all: Vec<&mut Session> = seeders.iter_mut().map(|(s, _, _, _)| s).collect();
        all.push(&mut leecher);
        run(&mut all, 2);
    }
    assert_eq!(
        leecher.engine.progress().connected_peers,
        limit,
        "every seeder is at 127.0.0.1: only {limit} may connect"
    );
    leecher.close_all();
    leech_store.close_all();
    let _ = std::fs::remove_dir_all(&leech_dir);
    for (mut s, store, dir, _) in seeders {
        s.close_all();
        store.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Dial `port` as a peer, handshake, and send a request no peer may send;
/// returns whether our handshake was answered.
fn misbehave(port: u16, sessions: &mut [&mut Session]) -> bool {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    stream.write_all(&build_handshake(INFO_HASH, [0; 8], [0xEE; 20])).unwrap();
    let mut answer = [0u8; 68];
    let mut got = 0;
    let deadline = Instant::now() + Duration::from_secs(3);
    while got < answer.len() && Instant::now() < deadline {
        for s in sessions.iter_mut() {
            s.tick(Duration::from_millis(5));
        }
        match stream.read(&mut answer[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => {}
        }
    }
    if got < answer.len() {
        return false;
    }
    // A request for zero bytes breaks the protocol.
    let mut request = vec![0, 0, 0, 13, 6];
    request.extend_from_slice(&[0; 12]);
    let _ = stream.write_all(&request);
    let until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < until {
        for s in sessions.iter_mut() {
            s.tick(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

#[test]
fn an_address_that_keeps_breaking_the_protocol_is_banned() {
    underpass_engine::guard::set_limit_loopback(true);
    let strikes = underpass_engine::reputation::violations();
    assert!(strikes > 0, "misbehaviour bans by default");
    let data = payload();
    let (mut seeder, store, dir, port) = session("violations", &data, true, 0xD0);
    for n in 1..=strikes {
        assert!(misbehave(port, &mut [&mut seeder]), "attempt {n} is still answered");
    }
    assert_eq!(seeder.engine.counters().peers_banned, 1, "{strikes} violations ban the address");
    assert!(!misbehave(port, &mut [&mut seeder]), "a banned address is not answered");
    seeder.close_all();
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}
