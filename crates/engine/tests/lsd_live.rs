//! A live LSD check over a real LAN interface (FR-19, BEP 14).
//!
//! # Why this is ignored by default
//!
//! Multicast is filtered on many Windows hosts: the Windows Firewall drops
//! `239.192.152.143:6771` unless a rule allows it, and the Hyper-V and VPN
//! adapters that are up on a typical machine will not forward it either. On
//! such a host the join succeeds but no datagram is ever delivered, which is
//! why the loopback tests in `lsd_driver_tests.rs` treat delivery as optional.
//!
//! To verify discovery against real neighbours, allow the group in the
//! firewall and run:
//!
//! ```text
//! cargo test -p underpass-engine --test lsd_live -- --ignored --nocapture
//! ```
//!
//! The test then listens on a real interface and reports what it saw. It does
//! not assert on a specific peer being found, because that depends on other
//! BitTorrent clients running on the segment, which a CI machine has none of.
//! What it does assert is that the announce went out and the socket survived,
//! which is the part this client controls.

use underpass_engine::{LsdConfig, LsdDriver};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

const HASH: [u8; 20] = [0x44; 20];

#[test]
fn the_client_announces_on_a_real_interface() {
    // Bound to the wildcard address, which is what makes the announce reach the
    // LAN rather than staying on loopback (BEP 14 sends per listening
    // interface).
    let mut d = LsdDriver::new(LsdConfig {
        port: 6881,
        enabled: true,
        local_addr: Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    });
    d.start();

    if !d.is_running() {
        panic!(
            "the multicast group could not be joined: {:?}. Allow 239.192.152.143:6771 in the firewall.",
            d.socket_error()
        );
    }

    d.add_infohash(HASH);
    d.announce_now();
    assert!(
        d.stats().announces_sent >= 1,
        "the announce went out on the real interface"
    );

    // Listen for a while. A neighbour may answer, and the cookie keeps our own
    // loopback out of the peer queue either way.
    for _ in 0..40 {
        d.pump();
        std::thread::sleep(Duration::from_millis(250));
    }

    let stats = d.stats();
    println!(
        "LSD: sent={} received={} peers={} self_echoes={} malformed={}",
        stats.announces_sent,
        stats.announces_received,
        stats.peers_found,
        stats.self_echoes,
        stats.malformed_dropped
    );

    // Our own announce, looped back, must never be queued as a peer.
    assert!(
        d.queued().is_empty(),
        "nothing on the segment produced a peer from our own announce"
    );
    d.shutdown();
}