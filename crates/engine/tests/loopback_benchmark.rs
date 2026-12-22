//! Loopback throughput benchmark: one seed, one leecher, 1 GiB (A0).
//!
//! This is the baseline for the runtime work in `PLAN-architecture.md` (A1 to
//! A4). Both sessions run as the host runs them: one `tick` per pass, a pass
//! every 250 ms, with the slow work (hashing, disk writes) inside the pass.
//! It prints MiB/s and the longest pass of each side.
//!
//! Ignored by default: it writes 2 GiB to the temp folder and takes minutes.
//!
//! ```text
//! cargo test --release -p underpass-engine --test loopback_benchmark -- --ignored --nocapture
//! ```
//!
//! `UNDERPASS_BENCH_MIB` changes the size (default 1024), and
//! `UNDERPASS_BENCH_TICK_MS` the pass interval (default 250, the host's).
//!
//! Since A3 a side also passes as soon as the network runtime or the disk
//! worker wakes it, as the host does; `UNDERPASS_BENCH_FIXED=1` keeps the
//! fixed interval, for comparison with the earlier figures.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig};

const PIECE_LEN: usize = 1024 * 1024;
const INFO_HASH: [u8; 20] = [0x42; 20];

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Piece `index`'s bytes, generated rather than held, so 1 GiB of payload
/// does not sit in memory.
fn piece(index: usize) -> Vec<u8> {
    let base = (index * PIECE_LEN) as u32;
    (0..PIECE_LEN as u32)
        .map(|i| (base.wrapping_add(i).wrapping_mul(2654435761) >> 11) as u8)
        .collect()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-bench-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn session_for(dir: &std::path::Path, hashes: &[[u8; 20]], id: u8) -> (Session, Arc<PieceStore>) {
    let total = (hashes.len() * PIECE_LEN) as u64;
    let geometry = Geometry::new(
        PIECE_LEN as u32,
        total,
        vec![FileSpec {
            relative: "data.bin".into(),
            length: total,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).unwrap());
    let engine = underpass_engine::TorrentEngine::new(
        store.clone(),
        &geometry,
        INFO_HASH,
        hashes.to_vec(),
        [0xAA; 20],
    );
    let s = Session::new(engine, SessionConfig::default(), [id; 20]);
    (s, store)
}

/// Pass timings for one side.
#[derive(Default)]
struct Passes {
    count: u64,
    longest: Duration,
    total: Duration,
}

impl Passes {
    fn record(&mut self, took: Duration) {
        self.count += 1;
        self.total += took;
        self.longest = self.longest.max(took);
    }

    fn line(&self, who: &str) -> String {
        let mean = if self.count == 0 { Duration::ZERO } else { self.total / self.count as u32 };
        format!(
            "{who}: {} passes, longest {:.1} ms, mean {:.2} ms",
            self.count,
            self.longest.as_secs_f64() * 1000.0,
            mean.as_secs_f64() * 1000.0
        )
    }
}

/// What wakes a waiting side: a count bumped by the network runtime and the
/// disk worker, as the host's inbox is.
#[derive(Default)]
struct Wakes {
    count: Mutex<u64>,
    changed: Condvar,
}

impl Wakes {
    fn wake(&self) {
        *self.count.lock().unwrap() += 1;
        self.changed.notify_all();
    }

    /// Wait until woken since `seen`, or until `timeout`.
    fn wait(&self, seen: &mut u64, timeout: Duration) {
        let guard = self.count.lock().unwrap();
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |count| *count == *seen)
            .unwrap();
        *seen = *guard;
    }
}

/// One host-style pass: tick, then wait out the rest of the interval, or
/// (unless `fixed`) until something wakes this side.
fn pass(
    s: &mut Session,
    interval: Duration,
    last: &mut Instant,
    passes: &mut Passes,
    wakes: &Wakes,
    seen: &mut u64,
    fixed: bool,
) {
    let now = Instant::now();
    let elapsed = now - *last;
    *last = now;
    s.tick(elapsed);
    let took = now.elapsed();
    passes.record(took);
    if let Some(rest) = interval.checked_sub(took) {
        if fixed {
            std::thread::sleep(rest);
        } else {
            wakes.wait(seen, rest);
        }
    }
}

#[test]
#[ignore = "writes 2 GiB and takes minutes; run by hand for the A0 baseline"]
fn loopback_one_seed_one_leecher() {
    let mib = env_or("UNDERPASS_BENCH_MIB", 1024).max(1) as usize;
    let interval = Duration::from_millis(env_or("UNDERPASS_BENCH_TICK_MS", 250));
    let fixed = std::env::var_os("UNDERPASS_BENCH_FIXED").is_some();
    let wakes = Arc::new(Wakes::default());
    let waker = wakes.clone();
    underpass_engine::net::set_waker(Some(Arc::new(move || waker.wake())));
    let pieces = mib * 1024 * 1024 / PIECE_LEN;
    let hashes: Vec<[u8; 20]> = (0..pieces).map(|i| underpass_hash::hash_piece_v1(&piece(i))).collect();

    let seed_dir = scratch("seed");
    let (mut seeder, seed_store) = session_for(&seed_dir, &hashes, 0xB1);
    let fill = Instant::now();
    for i in 0..pieces {
        seeder.engine.route_block(i as u32, 0, &piece(i));
    }
    assert!(seeder.engine.is_complete(), "the seed holds every piece");
    println!("seed filled {mib} MiB in {:.1} s", fill.elapsed().as_secs_f64());
    let port = seeder.start_listening().expect("the seed binds a port");

    let dl_dir = scratch("dl");
    let (mut leecher, dl_store) = session_for(&dl_dir, &hashes, 0xB2);
    // The leecher hashes and writes on a disk worker, as the host does (A1).
    // UNDERPASS_BENCH_INLINE=1 measures the old inline path instead.
    let worker = underpass_disk::DiskWorker::spawn().expect("the disk worker starts");
    let waker = wakes.clone();
    worker.set_waker(Some(Arc::new(move || waker.wake())));
    if std::env::var_os("UNDERPASS_BENCH_INLINE").is_none() {
        leecher.engine.set_disk(Some(worker.client()));
        // The seed reads its upload blocks there too (A3).
        seeder.engine.set_disk(Some(worker.client()));
    }
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    leecher.add_known_peer(addr);

    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let seed_wakes = wakes.clone();
    let seeder_thread = std::thread::spawn(move || {
        let mut passes = Passes::default();
        let mut last = Instant::now();
        let mut seen = 0;
        while !flag.load(Ordering::Relaxed) {
            pass(&mut seeder, interval, &mut last, &mut passes, &seed_wakes, &mut seen, fixed);
        }
        seeder.close_all();
        passes
    });

    // At the 4 MiB/s the review estimated, 1 GiB takes about 4.5 minutes.
    let budget = Duration::from_secs(60 + mib as u64 * 2);
    let start = Instant::now();
    let mut passes = Passes::default();
    let mut last = start;
    let mut connected_at = None;
    let mut seen = 0;
    while !leecher.engine.is_complete() && start.elapsed() < budget {
        pass(&mut leecher, interval, &mut last, &mut passes, &wakes, &mut seen, fixed);
        if connected_at.is_none() && leecher.engine.counters().downloaded > 0 {
            connected_at = Some(Instant::now());
        }
    }
    let took = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    let seed_passes = seeder_thread.join().expect("the seed thread");

    let downloaded = leecher.engine.counters().downloaded;
    let moving = connected_at.map(|t| t.elapsed()).unwrap_or(took);
    let mib_done = downloaded as f64 / (1024.0 * 1024.0);
    println!(
        "---- loopback benchmark ({mib} MiB, {} ms passes{}) ----",
        interval.as_millis(),
        if fixed { ", fixed" } else { ", woken" }
    );
    println!(
        "downloaded {mib_done:.1} MiB in {:.1} s: {:.2} MiB/s overall, {:.2} MiB/s from the first block",
        took.as_secs_f64(),
        mib_done / took.as_secs_f64(),
        mib_done / moving.as_secs_f64()
    );
    println!("{}", passes.line("leecher"));
    println!("{}", seed_passes.line("seed"));

    let complete = leecher.engine.is_complete();
    leecher.close_all();
    drop(worker);
    seed_store.close_all();
    dl_store.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
    assert!(complete, "the leecher finished within {budget:?}");
}
