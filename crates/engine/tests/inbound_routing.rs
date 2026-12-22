//! One listening socket serves two torrents: a peer reaches the session that
//! serves the torrent its handshake names (FR-23).
//!
//! This is the behaviour that makes a second torrent usable: binding a socket
//! per torrent meant the second one failed with WSAEADDRINUSE and could never
//! seed or be dialled back.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig, SessionListener};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PIECE_LEN: usize = 32 * 1024;
/// The two torrents the listener serves, and one it does not.
const HASH_A: [u8; 20] = [0xA1; 20];
const HASH_B: [u8; 20] = [0xB2; 20];
const HASH_UNKNOWN: [u8; 20] = [0xC3; 20];

fn scratch(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-inbound-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

/// A session for a one-piece torrent whose info hash is `hash`.
fn session_for(dir: &std::path::Path, hash: [u8; 20]) -> Session {
    let data = vec![0x5Au8; PIECE_LEN];
    let geometry = Geometry::new(
        PIECE_LEN as u32,
        data.len() as u64,
        vec![FileSpec {
            relative: "data.bin".into(),
            length: data.len() as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).expect("store opens"));
    let hashes = vec![underpass_hash::hash_piece_v1(&data)];
    let engine = underpass_engine::TorrentEngine::new(store, &geometry, hash, hashes, [0xAA; 20]);
    Session::new(
        engine,
        SessionConfig {
            listen_port: 0,
            ..Default::default()
        },
        // Each session is its own client, so each has its own peer id: a
        // session drops a connection that answers with its own id.
        {
            static NEXT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xA0);
            [NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed); 20]
        },
    )
}

/// Dial the listener for `hash` from a thread, because the dial blocks on the
/// handshake that the main thread is answering.
fn dial_in_thread(port: u16, hash: [u8; 20], dir: PathBuf) -> std::thread::JoinHandle<Session> {
    std::thread::spawn(move || {
        let mut client = session_for(&dir, hash);
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        client.add_known_peer(addr);
        // The dial runs on the network thread, so the client ticks until it
        // has landed (the listener answers on the test's thread) or failed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let report = client.tick(Duration::from_millis(10));
            if client.connection_count() > 0 || !report.dial_failures.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        client
    })
}

/// Route whatever the listener has, until `routed` connections have landed or
/// the budget runs out.
fn pump_until(listener: &SessionListener, sessions: &mut [&mut Session], want: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut routed = 0;
    while routed < want && Instant::now() < deadline {
        routed += listener.pump(sessions);
        std::thread::sleep(Duration::from_millis(5));
    }
    routed
}

#[test]
fn a_peer_reaches_the_torrent_it_asks_for() {
    let listener = SessionListener::bind(0).expect("the listener binds");
    let a_dir = scratch("route-a");
    let b_dir = scratch("route-b");
    let mut a = session_for(&a_dir, HASH_A);
    let mut b = session_for(&b_dir, HASH_B);

    // A client that wants torrent B.
    let client_dir = scratch("route-client");
    let client = dial_in_thread(listener.port(), HASH_B, client_dir.clone());
    let routed = {
        let mut sessions: Vec<&mut Session> = vec![&mut a, &mut b];
        pump_until(&listener, &mut sessions, 1)
    };
    let mut client = client.join().expect("the client thread ends");

    assert_eq!(routed, 1, "the listener routed the connection");
    assert_eq!(b.connection_count(), 1, "it landed in the torrent B session");
    assert_eq!(a.connection_count(), 0, "torrent A never saw it");

    // The routed connection is live: both ends exchange their opening
    // exchange, which is what proves it was adopted, not just accepted.
    for _ in 0..40 {
        a.tick(Duration::from_millis(10));
        let _ = b.tick(Duration::from_millis(10));
        let _ = client.tick(Duration::from_millis(10));
        if b.engine.counters().uploaded > 0 {
            break;
        }
    }
    assert_eq!(b.connection_count(), 1, "the connection stays up");
    assert_eq!(a.connection_count(), 0);

    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
    let _ = std::fs::remove_dir_all(&client_dir);
}

#[test]
fn a_peer_asking_for_an_unknown_torrent_is_dropped() {
    let listener = SessionListener::bind(0).expect("the listener binds");
    let a_dir = scratch("unknown-a");
    let b_dir = scratch("unknown-b");
    let mut a = session_for(&a_dir, HASH_A);
    let mut b = session_for(&b_dir, HASH_B);

    let client_dir = scratch("unknown-client");
    let client = dial_in_thread(listener.port(), HASH_UNKNOWN, client_dir.clone());
    let routed = {
        let mut sessions: Vec<&mut Session> = vec![&mut a, &mut b];
        pump_until(&listener, &mut sessions, 1)
    };
    let client = client.join().expect("the client thread ends");

    assert_eq!(routed, 0, "nothing was routed");
    assert_eq!(a.connection_count(), 0);
    assert_eq!(b.connection_count(), 0);
    assert_eq!(
        client.connection_count(),
        0,
        "the peer was not left holding a connection"
    );

    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
    let _ = std::fs::remove_dir_all(&client_dir);
}
