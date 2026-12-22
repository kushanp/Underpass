//! The DHT against the real network (FR-17).
//!
//! Every other DHT test runs this client against itself, which is how a
//! wire-format mistake (a `get_nodes` method that does not exist, a hash sent
//! as `target` instead of `info_hash`) passed every test and failed every
//! real node. This one talks to the public bootstrap nodes, so it is ignored
//! by default.

use underpass_engine::{DhtConfig, DhtDriver};
use std::time::{Duration, Instant};

#[test]
#[ignore = "talks to the public DHT; run explicitly"]
fn the_public_dht_answers_and_finds_peers() {
    let seeds = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(underpass_dht::routing::resolve_public_bootstrap());
    println!("{} bootstrap node(s) resolved", seeds.len());
    assert!(!seeds.is_empty(), "the bootstrap hosts resolve");

    // Port 0: a free port, so this can run beside a running client.
    let mut dht = DhtDriver::new(DhtConfig {
        port: 0,
        ..Default::default()
    });
    dht.start(seeds);

    // The project's test torrent, Big Buck Bunny, a long-lived public swarm.
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bbb.torrent"))
        .expect("bbb.torrent is in the repository root");
    let info_hash = underpass_core::parse_torrent(&raw).expect("it parses").info_hash;
    let started = Instant::now();
    let mut asked = false;
    let mut found = 0usize;
    while started.elapsed() < Duration::from_secs(30) {
        dht.pump();
        if !asked && dht.stats().nodes_known >= 8 {
            dht.find_peers(&info_hash);
            asked = true;
        }
        found += dht
            .take_peers_by_hash()
            .iter()
            .filter(|(h, _)| *h == info_hash)
            .count();
        if started.elapsed().as_millis() % 2000 < 50 {
            let c = dht.counters();
            println!(
                "t={:>2}s nodes={} sent={} answered={} errors={} malformed={} found={found}",
                started.elapsed().as_secs(),
                dht.stats().nodes_known,
                c.queries_sent,
                c.responses_received,
                c.errors_received,
                dht.stats().malformed_dropped
            );
        }
        if found >= 10 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let c = dht.counters();
    assert!(c.responses_received > 0, "real nodes answer our queries");
    assert!(found > 0, "the DHT found peers for a public torrent");
}
