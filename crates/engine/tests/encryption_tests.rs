//! Protocol encryption end to end: two real sessions over loopback sockets,
//! with the encrypted handshake on the network thread and RC4 in the
//! transport, plus the fallbacks for peers that only speak plain.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use underpass_core::EncryptionMode;
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Config, Session, SessionConfig, SessionListener};

const PIECE_LEN: usize = 256 * 1024;
const PIECES: usize = 2;

/// Settings for one test's sessions and listener. Each test has its own, so
/// they no longer take turns with a process-wide mode.
fn with_mode(mode: EncryptionMode) -> Arc<Config> {
    let config = Config::shared();
    config.set_encryption(mode);
    config
}

fn payload() -> Vec<u8> {
    (0..(PIECE_LEN * PIECES) as u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
        .collect()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-enc-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn session_for(
    dir: &std::path::Path,
    data: &[u8],
    info_hash: [u8; 20],
    config: &Arc<Config>,
) -> (Session, Arc<PieceStore>) {
    let geometry = Geometry::new(
        PIECE_LEN as u32,
        data.len() as u64,
        vec![FileSpec {
            relative: "data.bin".into(),
            length: data.len() as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).unwrap());
    let hashes: Vec<[u8; 20]> = data.chunks(PIECE_LEN).map(underpass_hash::hash_piece_v1).collect();
    let engine =
        underpass_engine::TorrentEngine::new(store.clone(), &geometry, info_hash, hashes, [0xAA; 20]);
    static NEXT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xB0);
    let id = [NEXT.fetch_add(1, Ordering::Relaxed); 20];
    let mut session = Session::new(
        engine,
        SessionConfig {
            listen_port: 0,
            ..Default::default()
        },
        id,
    );
    session.share(config.clone());
    (session, store)
}

/// A seeder holding the whole payload.
fn seeder_for(name: &str, data: &[u8], info_hash: [u8; 20], config: &Arc<Config>) -> (Session, std::path::PathBuf) {
    let dir = scratch(name);
    let (mut seeder, _) = session_for(&dir, data, info_hash, config);
    for p in 0..PIECES {
        seeder
            .engine
            .route_block(p as u32, 0, &data[p * PIECE_LEN..(p + 1) * PIECE_LEN]);
    }
    (seeder, dir)
}

/// Tick `leecher` until `done` holds, collecting dial failures on the way.
fn pump(leecher: &mut Session, mut done: impl FnMut(&Session) -> bool, limit: Duration) -> (bool, Vec<String>) {
    let deadline = Instant::now() + limit;
    let mut failures = Vec::new();
    while Instant::now() < deadline {
        let report = leecher.tick(Duration::from_millis(10));
        failures.extend(report.dial_failures.into_iter().map(|(_, why)| why));
        if done(leecher) {
            return (true, failures);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    (false, failures)
}

/// Run a seeder behind the client's shared listening socket, which is the
/// path a real inbound peer takes. Returns its port and a stop switch.
fn serve_through_listener(
    mut seeder: Session,
    config: &Arc<Config>,
) -> (u16, Arc<AtomicBool>, std::thread::JoinHandle<Vec<String>>) {
    let mut listener = SessionListener::bind(0).expect("a port binds");
    listener.share(config.clone());
    let port = listener.port();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut transports = Vec::new();
        while Instant::now() < deadline && !flag.load(Ordering::Relaxed) {
            listener.pump(&mut [&mut seeder]);
            seeder.tick(Duration::from_millis(10));
            for peer in seeder.connected_peers() {
                if !transports.iter().any(|t| t == peer.transport) {
                    transports.push(peer.transport.to_string());
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        transports
    });
    (port, stop, thread)
}

fn transports(s: &Session) -> Vec<String> {
    s.connected_peers().iter().map(|p| p.transport.to_string()).collect()
}

#[test]
fn a_download_completes_over_an_encrypted_connection() {
    let config = with_mode(EncryptionMode::Required);
    let data = payload();
    let info_hash = [0x51; 20];
    let (seeder, seed_dir) = seeder_for("seed-req", &data, info_hash, &config);
    let (port, stop, thread) = serve_through_listener(seeder, &config);

    let dl_dir = scratch("dl-req");
    let (mut leecher, dl_store) = session_for(&dl_dir, &data, info_hash, &config);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());

    let (complete, failures) = pump(&mut leecher, |s| s.engine.is_complete(), Duration::from_secs(20));
    let leecher_transports = transports(&leecher);
    stop.store(true, Ordering::Relaxed);
    let seeder_transports = thread.join().unwrap();

    assert!(complete, "the whole torrent transferred; dial failures: {failures:?}");
    for p in 0..PIECES {
        assert_eq!(
            dl_store.read_piece(p as u32).unwrap(),
            data[p * PIECE_LEN..(p + 1) * PIECE_LEN],
            "piece {p}"
        );
    }
    assert_eq!(leecher_transports, ["TCP, encrypted"], "the dialling side");
    assert_eq!(seeder_transports, ["TCP, encrypted"], "the accepting side");

    leecher.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}

#[test]
fn the_default_mode_encrypts_when_the_peer_can() {
    let config = with_mode(EncryptionMode::Preferred);
    let data = payload();
    let info_hash = [0x52; 20];
    let (seeder, seed_dir) = seeder_for("seed-pref", &data, info_hash, &config);
    let (port, stop, thread) = serve_through_listener(seeder, &config);

    let dl_dir = scratch("dl-pref");
    let (mut leecher, _) = session_for(&dl_dir, &data, info_hash, &config);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());
    let (complete, failures) = pump(&mut leecher, |s| s.engine.is_complete(), Duration::from_secs(20));
    let leecher_transports = transports(&leecher);
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();

    assert!(complete, "the torrent transferred; dial failures: {failures:?}");
    assert_eq!(leecher_transports, ["TCP, encrypted"]);

    leecher.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}

/// A seeder that only understands the plain handshake: the session's own
/// listening socket reads 68 bytes and drops anything else, which is what a
/// client without encryption does.
fn serve_plain_only(mut seeder: Session) -> (u16, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let port = seeder.start_listening().expect("a port binds");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && !flag.load(Ordering::Relaxed) {
            seeder.tick(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    (port, stop, thread)
}

#[test]
fn a_peer_without_encryption_is_dialled_again_in_the_clear() {
    let config = with_mode(EncryptionMode::Preferred);
    let data = payload();
    let info_hash = [0x53; 20];
    let (seeder, seed_dir) = seeder_for("seed-plain", &data, info_hash, &config);
    let (port, stop, thread) = serve_plain_only(seeder);

    let dl_dir = scratch("dl-plain");
    let (mut leecher, _) = session_for(&dl_dir, &data, info_hash, &config);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());
    let (complete, failures) = pump(&mut leecher, |s| s.engine.is_complete(), Duration::from_secs(20));
    let leecher_transports = transports(&leecher);
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();

    assert!(complete, "the torrent transferred; dial failures: {failures:?}");
    assert_eq!(leecher_transports, ["TCP"], "the fallback connection is plain");

    leecher.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}

#[test]
fn requiring_encryption_refuses_a_peer_without_it() {
    let config = with_mode(EncryptionMode::Required);
    let data = payload();
    let info_hash = [0x54; 20];
    let (seeder, seed_dir) = seeder_for("seed-refuse", &data, info_hash, &config);
    let (port, stop, thread) = serve_plain_only(seeder);

    let dl_dir = scratch("dl-refuse");
    let (mut leecher, _) = session_for(&dl_dir, &data, info_hash, &config);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while seen.is_empty() && Instant::now() < deadline {
        let report = leecher.tick(Duration::from_millis(10));
        seen.extend(report.dial_failures.into_iter().map(|(_, why)| why));
        std::thread::sleep(Duration::from_millis(5));
    }
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();

    assert_eq!(leecher.connection_count(), 0, "no plain connection is made");
    assert!(
        seen.iter().any(|why| why.starts_with("no encrypted connection")),
        "the dial failed for want of encryption: {seen:?}"
    );

    leecher.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}

/// Open a plain connection to `port` and send a BEP 3 handshake. Returns the
/// handshake that came back, if one did.
fn plain_handshake(port: u16, info_hash: [u8; 20]) -> Option<Vec<u8>> {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream
        .write_all(&underpass_wire::build_handshake(info_hash, [0; 8], [0xC7; 20]))
        .ok()?;
    let mut theirs = vec![0u8; underpass_wire::HANDSHAKE_LEN];
    stream.read_exact(&mut theirs).ok()?;
    Some(theirs)
}

#[test]
fn a_plain_inbound_peer_is_accepted_unless_encryption_is_required() {
    let data = payload();
    let info_hash = [0x55; 20];
    // One configuration, changed while the listener runs: the change reaches
    // the next inbound peer.
    let config = with_mode(EncryptionMode::Preferred);
    let (seeder, seed_dir) = seeder_for("seed-inbound", &data, info_hash, &config);
    let (port, stop, thread) = serve_through_listener(seeder, &config);

    {
        let theirs = plain_handshake(port, info_hash).expect("a plain peer is answered");
        let parsed = underpass_wire::parse_handshake(&theirs).expect("a handshake");
        assert_eq!(parsed.info_hash, info_hash);
    }
    {
        config.set_encryption(EncryptionMode::Required);
        assert!(plain_handshake(port, info_hash).is_none(), "a plain peer is dropped");
    }

    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&seed_dir);
}

#[test]
fn turning_encryption_off_dials_in_the_clear() {
    let config = with_mode(EncryptionMode::Off);
    let data = payload();
    let info_hash = [0x56; 20];
    let (seeder, seed_dir) = seeder_for("seed-off", &data, info_hash, &config);
    let (port, stop, thread) = serve_through_listener(seeder, &config);

    let dl_dir = scratch("dl-off");
    let (mut leecher, _) = session_for(&dl_dir, &data, info_hash, &config);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());
    let (complete, failures) = pump(&mut leecher, |s| s.engine.is_complete(), Duration::from_secs(20));
    let leecher_transports = transports(&leecher);
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();

    assert!(complete, "the torrent transferred; dial failures: {failures:?}");
    assert_eq!(leecher_transports, ["TCP"]);

    leecher.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}
