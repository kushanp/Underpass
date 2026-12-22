//! Session tests against the synchronous transport (FR-26, FR-10).
//!
//! The session no longer awaits: it drives non-blocking sockets from its own
//! `tick`, so these tests use plain threads and real loopback sockets.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig};
use underpass_wire::Message;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

const PIECE_LEN: usize = 256 * 1024;
/// The info hash the sessions and their fake peers agree on (BEP 3).
const INFO_HASH: [u8; 20] = [0x77; 20];


/// A listening socket that completes the handshake and then behaves as a peer.
///
/// `hold` is how long the peer keeps the connection open, which the upload test
/// needs to be long enough for the tick to answer.
fn fake_peer() -> (SocketAddr, std::thread::JoinHandle<u32>) {
    fake_peer_holding(Duration::from_millis(600))
}

/// A peer that keeps its connection open for `hold`.
fn fake_peer_holding(hold: Duration) -> (SocketAddr, std::thread::JoinHandle<u32>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the peer binds");
    let addr = listener.local_addr().expect("an address");
    let handle = std::thread::spawn(move || {
        let mut served = 0u32;
        if let Ok((mut stream, _)) = listener.accept() {
            // Read the client's handshake, then send ours.
            let mut hs = [0u8; 68];
            use std::io::Read;
            if stream.read_exact(&mut hs).is_ok() {
                use std::io::Write;
                let ours = underpass_wire::build_handshake(INFO_HASH, [0u8; 8], [0xBB; 20]);
                if stream.write_all(&ours).is_ok() {
                    let _ = stream.flush();
                    // Hold the connection so the client can see it.
                    std::thread::sleep(hold);
                    served += 1;
                }
            }
        }
        served
    });
    (addr, handle)
}

fn session_with(
    tmp: &std::path::Path,
    pieces: usize,
    config: SessionConfig,
) -> (Session, Arc<PieceStore>) {
    let piece_len = PIECE_LEN as u32;
    let payload: Vec<u8> = (0..(piece_len as usize * pieces)).map(|i| (i % 251) as u8).collect();
    let hashes: Vec<[u8; 20]> = payload
        .chunks(piece_len as usize)
        .map(underpass_hash::hash_piece_v1)
        .collect();
    let geometry = Geometry::new(
        piece_len,
        payload.len() as u64,
        vec![FileSpec {
            relative: "data.bin".into(),
            length: payload.len() as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(tmp.to_path_buf(), geometry.clone()).unwrap());
    let engine = underpass_engine::TorrentEngine::new(
        store.clone(),
        &geometry,
        INFO_HASH,
        hashes,
        [0xAA; 20],
    );
    (Session::new(engine, config, [0xAA; 20]), store)
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-sess-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn a_new_session_has_no_connections_and_is_under_the_limit() {
    let (s, store) = session_with(&scratch("empty"), 2, SessionConfig::default());
    assert_eq!(s.connection_count(), 0);
    assert!(!s.at_connection_limit());
    drop(store);
}

#[test]
fn a_session_at_max_connections_refuses_new_ones() {
    let (s, store) = session_with(
        &scratch("limit"),
        2,
        SessionConfig {
            max_connections: 0,
            ..Default::default()
        },
    );
    assert!(s.at_connection_limit(), "a zero limit is immediately reached");
    drop(store);
}

#[test]
fn connecting_to_a_peer_registers_a_connection() {
    let dir = scratch("connect");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    let (addr, _peer) = fake_peer();
    s.connect_outbound(addr).expect("the handshake completes");
    assert_eq!(s.connection_count(), 1);
    let peers = s.connected_peers();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].address, addr.to_string());
    assert_eq!(peers[0].transport, "TCP");
    assert_eq!((peers[0].download_rate, peers[0].upload_rate), (0, 0));
    s.close_all();
    assert_eq!(s.connection_count(), 0);
    assert!(s.connected_peers().is_empty());
    drop(store);
}

#[test]
fn a_connection_beyond_the_limit_is_refused() {
    let dir = scratch("connect-limit");
    let (mut s, store) = session_with(
        &dir,
        2,
        SessionConfig {
            max_connections: 1,
            ..Default::default()
        },
    );
    let (a1, _p1) = fake_peer();
    let (a2, _p2) = fake_peer();
    s.connect_outbound(a1).expect("first connect");
    assert!(s.at_connection_limit());
    assert!(
        s.connect_outbound(a2).is_err(),
        "a second connection exceeds the limit"
    );
    assert_eq!(s.connection_count(), 1);
    s.close_all();
    drop(store);
}

#[test]
fn a_known_peer_is_dialled_on_the_next_tick() {
    // This is the path that makes the running client connect to peers the
    // tracker and DHT found (FR-25, FR-26).
    // The scripted peer speaks the plain protocol and takes one connection,
    // so the client must not spend that connection offering encryption.
    let dir = scratch("known");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    let plain = underpass_engine::Config::shared();
    plain.set_encryption(underpass_core::EncryptionMode::Off);
    s.share(plain);
    let (addr, _peer) = fake_peer();
    s.add_known_peer(addr);
    // The first tick starts the dial; it completes on the network thread and
    // is attached by a later tick, without any tick waiting for it.
    let mut connected = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while connected == 0 && std::time::Instant::now() < deadline {
        connected += s.tick(Duration::from_millis(10)).connected;
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(connected, 1, "the known peer was dialled");
    assert_eq!(s.connection_count(), 1);
    s.close_all();
    drop(store);
}

#[test]
fn an_idle_connection_is_reaped_by_the_tick() {
    let dir = scratch("idle");
    let (mut s, store) = session_with(
        &dir,
        2,
        SessionConfig {
            idle_timeout: Duration::from_millis(50),
            ..Default::default()
        },
    );
    let (addr, _peer) = fake_peer();
    s.connect_outbound(addr).expect("connect");
    assert_eq!(s.connection_count(), 1);
    std::thread::sleep(Duration::from_millis(120));
    let report = s.tick(Duration::from_millis(60));
    assert_eq!(s.connection_count(), 0, "the idle connection was reaped");
    assert_eq!(report.dropped.len(), 1);
    drop(store);
}

#[test]
fn the_ratio_limit_does_not_trip_with_nothing_downloaded() {
    let (mut s, store) = session_with(
        &scratch("ratio"),
        2,
        SessionConfig {
            ratio_limit: Some(1.0),
            ..Default::default()
        },
    );
    let report = s.tick(Duration::from_millis(10));
    assert!(!report.ratio_limit_reached);
    drop(store);
}

#[test]
fn the_ratio_limit_trips_after_uploading() {
    let (mut s, store) = session_with(
        &scratch("ratio-trip"),
        2,
        SessionConfig {
            ratio_limit: Some(1.0),
            ..Default::default()
        },
    );
    // Record a real download, then an equal amount of upload. The payload must
    // match the hashes the session was built with, or the piece is rejected.
    let piece_len = PIECE_LEN;
    let payload: Vec<u8> = (0..(piece_len * 2)).map(|i| (i % 251) as u8).collect();
    s.engine.route_block(0, 0, &payload[0..piece_len]);
    assert!(s.engine.counters().downloaded > 0, "the download was recorded");
    s.engine.add_uploaded(piece_len as u64);
    assert!(s.engine.ratio().unwrap_or(0.0) >= 1.0);

    let report = s.tick(Duration::from_millis(10));
    assert!(report.ratio_limit_reached, "the ratio limit stops the torrent");
    let second = s.tick(Duration::from_millis(10));
    assert!(!second.ratio_limit_reached, "reported only once");
    drop(store);
}

#[test]
fn completion_is_reported_once() {
    let dir = scratch("completion");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    let piece_len = PIECE_LEN;
    let payload: Vec<u8> = (0..(piece_len * 2)).map(|i| (i % 251) as u8).collect();
    s.engine.route_block(0, 0, &payload[0..piece_len]);
    s.engine.route_block(1, 0, &payload[piece_len..]);
    assert!(s.engine.is_complete());

    let report = s.tick(Duration::from_millis(1));
    assert!(report.completed, "completion reported");
    let second = s.tick(Duration::from_millis(1));
    assert!(!second.completed, "reported only once");
    assert_eq!(store.read_piece(0).unwrap(), &payload[0..piece_len]);
    drop(store);
}

/// The seeding path: a peer asks for a block we hold, and gets it (FR-15).
#[test]
fn a_peer_request_is_answered_with_the_block() {
    let dir = scratch("upload");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    let piece_len = PIECE_LEN;
    let payload: Vec<u8> = (0..(piece_len * 2)).map(|i| (i % 251) as u8).collect();
    s.engine.route_block(0, 0, &payload[0..piece_len]);

    // Register a connection that stays up while the tick answers it.
    let (addr, _peer) = fake_peer_holding(Duration::from_millis(900));
    let conn = s.connect_outbound(addr).expect("connect");
    let peer_id = s.peer_of_conn(conn);
    // The peer wants data and the choker has a free slot for it (BEP 3).
    let _ = s.engine.on_peer_message(peer_id, Message::interested());
    assert!(!s.engine.poll_choking().is_empty(), "the peer is unchoked");
    // The engine only raises the request for a piece we hold.
    let request = Message::Request {
        index: 0,
        begin: 0,
        length: 1024,
    };
    let (replies, close) = s.engine.on_peer_message(peer_id, request);
    assert!(close.is_none());
    let _ = replies;

    // The session turns it into a piece on the next tick.
    let report = s.tick(Duration::from_millis(20));
    assert!(
        report.blocks_uploaded >= 1,
        "a block was served, report={report:?}"
    );
    assert!(s.engine.counters().uploaded > 0, "upload bytes recorded");
    drop(store);
}

/// Loopback addresses nothing listens on: each dial to them is refused.
fn refused_addrs(n: usize) -> Vec<SocketAddr> {
    // Bind and drop, so the port is known to be free right now.
    (0..n)
        .map(|_| {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("addr")
        })
        .collect()
}

#[test]
fn dials_run_concurrently_without_blocking_the_tick() {
    // A public swarm is mostly unreachable. Dialling one peer per tick with a
    // blocking connect kept the engine inside timeouts (FR-26, NFR-13).
    let dir = scratch("concurrent");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    for addr in refused_addrs(40) {
        s.add_known_peer(addr);
    }
    let started = std::time::Instant::now();
    s.tick(Duration::from_millis(10));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the tick did not wait on any dial ({:?})",
        started.elapsed()
    );
    assert_eq!(
        s.dials_in_flight(),
        underpass_engine::session::MAX_HALF_OPEN,
        "the half-open cap bounds the dials started at once"
    );
    drop(store);
}

#[test]
fn a_failed_peer_backs_off_instead_of_being_redialled() {
    let dir = scratch("backoff");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    let addr = refused_addrs(1)[0];
    s.add_known_peer(addr);
    let mut failures = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while failures == 0 && std::time::Instant::now() < deadline {
        failures += s.tick(Duration::from_millis(10)).dial_failures.len();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(failures, 1, "the refused dial was reported");
    // The address is still known, so it can be retried later, but the next
    // ticks do not dial it again straight away.
    assert!(s.known_peers().contains(&addr));
    for _ in 0..5 {
        s.tick(Duration::from_millis(10));
    }
    assert_eq!(s.dials_in_flight(), 0, "no immediate redial");
    drop(store);
}

#[test]
fn the_known_list_is_bounded() {
    let dir = scratch("bounded");
    let (mut s, store) = session_with(&dir, 2, SessionConfig::default());
    for i in 0..(underpass_engine::session::MAX_KNOWN_PEERS as u32 + 500) {
        let ip = std::net::Ipv4Addr::from(0x0A00_0000 + i);
        s.add_known_peer(SocketAddr::from((ip, 6881)));
    }
    assert_eq!(s.known_peers().len(), underpass_engine::session::MAX_KNOWN_PEERS);
    drop(store);
}
