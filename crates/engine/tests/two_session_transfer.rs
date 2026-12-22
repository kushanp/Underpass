//! Two real sessions transfer data: one seeds, one downloads (FR-15).
//!
//! This is the end-to-end proof that wiring connections and block serving
//! works. A seeder session holds a piece on disk and listens; a leecher session
//! connects, requests, verifies, and stores the same bytes. Everything runs on
//! real loopback sockets with the real protocol and real SHA-1 verification.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const PIECE_LEN: usize = 256 * 1024;
const PIECES: usize = 2;
const BLOCK_LEN: usize = 16 * 1024;
/// The info hash both sessions serve, which their handshakes name (BEP 3).
const INFO_HASH: [u8; 20] = [0x77; 20];

/// Deterministic payload, so a failure is reproducible.
fn payload() -> Vec<u8> {
    (0..(PIECE_LEN * PIECES) as u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
        .collect()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-xfer-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

/// Build a session over a fresh store for `payload`.
fn session_for(
    dir: &std::path::Path,
    data: &[u8],
    listen_port: u16,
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
    let hashes: Vec<[u8; 20]> = data
        .chunks(PIECE_LEN)
        .map(underpass_hash::hash_piece_v1)
        .collect();
    let engine = underpass_engine::TorrentEngine::new(
        store.clone(),
        &geometry,
        INFO_HASH,
        hashes,
        [0xAA; 20],
    );
    let s = Session::new(
        engine,
        SessionConfig {
            listen_port,
            ..Default::default()
        },
        // Two clients never share a peer id, and the session drops a
        // connection whose handshake carries its own id (it has dialled
        // itself), so every session built here gets its own.
        {
            static NEXT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xA0);
            [NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed); 20]
        },
    );
    (s, store)}

/// Pump `s` until `done` holds or the budget runs out.
fn pump(s: &mut Session, mut done: impl FnMut(&Session) -> bool) -> bool {
    let t0 = std::time::Instant::now();
    let deadline = t0 + Duration::from_secs(20);
    let mut ticks = 0u32;
    let mut reported = std::collections::BTreeSet::new();
    while std::time::Instant::now() < deadline {
        let report = s.tick(Duration::from_millis(10));
        for (addr, why) in &report.dial_failures {
            if reported.insert(format!("fail {addr}")) {
                println!("dial {addr} failed: {why}");
            }
        }
        for addr in &report.new_peers {
            if reported.insert(format!("ok {addr}")) {
                println!("connected to {addr}");
            }
        }
        for (addr, why) in &report.dropped {
            if reported.insert(format!("drop {addr}")) {
                println!("dropped {addr}: {why}");
            }
        }
        ticks += 1;
        if done(s) {
            println!("pump: done after {ticks} ticks, {:?}", t0.elapsed());
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!(
        "pump: TIMED OUT after {ticks} ticks, conns={}, downloaded={}",
        s.connection_count(),
        s.engine.counters().downloaded
    );
    false
}

#[test]
fn one_session_seeds_another_downloads() {
    let data = payload();
    let hashes: Vec<[u8; 20]> = data.chunks(PIECE_LEN).map(underpass_hash::hash_piece_v1).collect();

    // The seeder: give it piece 0 on disk, then let it serve.
    let seed_dir = scratch("seed");
    let (mut seeder, seed_store) = session_for(&seed_dir, &data, 0);
    seeder
        .engine
        .route_block(0, 0, &data[0..PIECE_LEN]);
    assert!(
        seeder.engine.has_piece(0),
        "the seeder holds piece 0 after verifying it"
    );
    let port = seeder
        .start_listening()
        .expect("the seeder binds a port");
    assert!(port > 0, "a real port was bound");

    // The leecher: same torrent, nothing on disk.
    let dl_dir = scratch("dl");
    let (mut leecher, dl_store) = session_for(&dl_dir, &data, 0);
    assert!(!leecher.engine.has_piece(0), "the leecher starts empty");

    // Point it at the seeder.
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    leecher.add_known_peer(addr);

    // Both run. The leecher should fetch, verify, and store piece 0.
    let target = hashes[0];
    let seeder_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = seeder_done.clone();
    let uploaded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counter = uploaded.clone();
    let seeder_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline && !flag.load(std::sync::atomic::Ordering::Relaxed) {
            seeder.tick(Duration::from_millis(10));
            counter.store(seeder.engine.counters().uploaded, std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(5));
        }
        seeder.engine.counters().uploaded
    });

    let downloaded = pump(&mut leecher, |s| s.engine.has_piece(0));
    seeder_done.store(true, std::sync::atomic::Ordering::Relaxed);
    let seeder_uploaded = seeder_thread.join().unwrap_or(0);

    println!(
        "leecher: connected={} downloaded={} uploaded={} pieces={}",
        leecher.connection_count(),
        leecher.engine.counters().downloaded,
        leecher.engine.counters().uploaded,
        leecher.engine.completed_pieces()
    );
    println!("seeder:  uploaded={seeder_uploaded} bytes");

    assert!(downloaded, "the leecher completed piece 0");
    assert_eq!(
        underpass_hash::hash_piece_v1(&dl_store.read_piece(0).unwrap()),
        target,
        "the stored piece matches the torrent's hash"
    );
    assert_eq!(
        dl_store.read_piece(0).unwrap(),
        data[0..PIECE_LEN],
        "the stored bytes are the seeder's bytes"
    );
    assert!(seeder_uploaded > 0, "the seeder recorded uploaded bytes");

    leecher.close_all();
    seed_store.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}

#[test]
fn a_download_fills_several_pieces() {
    let data = payload();
    let seed_dir = scratch("seed2");
    let (mut seeder, seed_store) = session_for(&seed_dir, &data, 0);
    // Give the seeder everything.
    for p in 0..PIECES {
        seeder
            .engine
            .route_block(p as u32, 0, &data[p * PIECE_LEN..(p + 1) * PIECE_LEN]);
    }
    let port = seeder.start_listening().expect("the seeder binds");

    let dl_dir = scratch("dl2");
    let (mut leecher, dl_store) = session_for(&dl_dir, &data, 0);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse().unwrap());

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let seeder_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline && !flag.load(std::sync::atomic::Ordering::Relaxed) {
            seeder.tick(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        seeder.engine.counters().uploaded
    });

    let complete = pump(&mut leecher, |s| s.engine.is_complete());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let seeder_uploaded = seeder_thread.join().unwrap_or(0);

    println!(
        "downloaded={} of {} bytes across {} pieces",
        leecher.engine.counters().downloaded,
        data.len(),
        leecher.engine.completed_pieces()
    );
    println!("uploaded by the seeder={seeder_uploaded} bytes");

    assert!(complete, "the whole torrent transferred");
    assert!(seeder_uploaded >= data.len() as u64, "the seeder sent the data");
    for p in 0..PIECES {
        let read = dl_store.read_piece(p as u32).unwrap();
        assert_eq!(read, data[p * PIECE_LEN..(p + 1) * PIECE_LEN], "piece {p}");
    }

    leecher.close_all();
    seed_store.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
}

/// The block size the scheduler uses, for the reader's benefit.
#[test]
fn the_block_size_is_the_protocol_default() {
    assert_eq!(BLOCK_LEN, 16 * 1024);
}

/// A super-seeding seed and two leechers that also trade with each other:
/// both finish, and the seed sends out about one copy of the data rather
/// than one per leecher (BEP 16).
#[test]
fn a_super_seed_serves_two_leechers_that_trade_between_themselves() {
    const MANY: usize = 8;
    let data: Vec<u8> = (0..(PIECE_LEN * MANY) as u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
        .collect();
    let seed_dir = scratch("super-seed");
    let (mut seeder, seed_store) = session_for(&seed_dir, &data, 0);
    for p in 0..MANY {
        seeder.engine.route_block(p as u32, 0, &data[p * PIECE_LEN..][..PIECE_LEN]);
    }
    let builtin = underpass_select::strategy::builtin();
    let rarest = underpass_select::strategy::find(&builtin, "rarest").unwrap();
    let settings = underpass_core::PickerSettings { super_seed: true, ..Default::default() };
    seeder.engine.set_picking(rarest.as_ref(), &settings, 1);
    assert!(seeder.engine.super_seeding());
    let seed_port = seeder.start_listening().unwrap();

    let a_dir = scratch("super-a");
    let b_dir = scratch("super-b");
    let (mut a, a_store) = session_for(&a_dir, &data, 0);
    let (mut b, b_store) = session_for(&b_dir, &data, 0);
    let a_port = a.start_listening().unwrap();
    let seed_addr: SocketAddr = format!("127.0.0.1:{seed_port}").parse().unwrap();
    a.add_known_peer(seed_addr);
    b.add_known_peer(seed_addr);
    b.add_known_peer(format!("127.0.0.1:{a_port}").parse().unwrap());

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let done = |s: &Session| s.engine.completed_pieces() as usize == MANY;
    while std::time::Instant::now() < deadline && !(done(&a) && done(&b)) {
        for s in [&mut seeder, &mut a, &mut b] {
            s.tick(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let sent = seeder.engine.counters().uploaded;
    println!(
        "seed sent {sent} bytes for {} of data; a {} pieces, b {} pieces; received a {} b {}; a sent {} b sent {}",
        data.len(),
        a.engine.completed_pieces(),
        b.engine.completed_pieces(),
        a.engine.counters().received,
        b.engine.counters().received,
        a.engine.counters().uploaded,
        b.engine.counters().uploaded,
    );
    assert!(done(&a) && done(&b), "both leechers finish");
    // Without super-seeding the seed sends a copy to each (2.0x to 2.1x)
    // and the leechers trade a tenth of the data between them; with it the
    // seed sends 1.5x to 1.8x and they trade 0.4x or more. Since A3 the seed
    // answers a request as it arrives, before an endgame cancel can stop
    // it, so on a torrent this small the figure varies more than it did on
    // 250 ms passes (a steady 1.46x).
    assert!(
        sent < 2 * data.len() as u64,
        "the seed sent under a copy per leecher ({sent} bytes)"
    );
    let traded = a.engine.counters().uploaded + b.engine.counters().uploaded;
    assert!(
        traded * 4 >= data.len() as u64,
        "the leechers traded between themselves ({traded} bytes)"
    );
    for s in [&mut seeder, &mut a, &mut b] {
        s.close_all();
    }
    for store in [&seed_store, &a_store, &b_store] {
        store.close_all();
    }
    for dir in [&seed_dir, &a_dir, &b_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
