//! Fifty peers hold what fifty connections held before A3 in the peer buffer
//! pool: the baseline each (NFR-7, PLAN-architecture.md A3). Its own test
//! binary, because the budget is the process's.

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use underpass_budget::Pool;
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::transport::CONNECTION_BUFFER_BASELINE;
use underpass_engine::{Session, SessionConfig};

const INFO_HASH: [u8; 20] = [0x51; 20];

#[test]
fn fifty_peers_reserve_the_baseline_each() {
    let dir = std::env::temp_dir().join(format!("underpass-link-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let piece = 256 * 1024u32;
    let geometry = Geometry::new(
        piece,
        u64::from(piece) * 4,
        vec![FileSpec { relative: "data.bin".into(), length: u64::from(piece) * 4, offset: 0 }],
    );
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let engine =
        underpass_engine::TorrentEngine::new(store, &geometry, INFO_HASH, vec![[0; 20]; 4], [0xAA; 20]);
    let config = SessionConfig { listen_port: 0, max_connections: 60, ..SessionConfig::default() };
    let mut session = Session::new(engine, config, [0xAA; 20]);
    let port = session.start_listening().expect("listens");

    let budget = underpass_budget::current();
    let before = budget.stats(Pool::PeerBuffers).live_bytes;
    let mut peers = Vec::new();
    for i in 0..50u8 {
        let mut peer = TcpStream::connect(("127.0.0.1", port)).unwrap();
        peer.write_all(&underpass_wire::build_handshake(INFO_HASH, [0; 8], [i; 20])).unwrap();
        peers.push(peer);
    }
    let until = Instant::now() + Duration::from_secs(20);
    while session.connection_count() < 50 {
        assert!(Instant::now() < until, "only {} admitted", session.connection_count());
        session.tick(Duration::from_millis(10));
    }
    // Let the opening exchanges go out, then look.
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(10));
        session.tick(Duration::from_millis(10));
    }
    let held = budget.stats(Pool::PeerBuffers).live_bytes - before;
    assert_eq!(held, 50 * CONNECTION_BUFFER_BASELINE as u64);
    session.close_all();
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}
