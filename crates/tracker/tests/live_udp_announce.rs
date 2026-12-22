//! A real UDP tracker answers this client's BEP 15 exchange.
//!
//! A mock tracker accepts whatever layout it was written to expect, so the
//! check that matters is whether an independent implementation — a public
//! tracker — reads the packets and answers them. Set `UNDERPASS_LIVE_UDP_TRACKER` to
//! a reachable `udp://` announce URL to run it.
//!
//! Ignored by default so the suite stays hermetic.

use underpass_tracker::{Announce, Announcer, MIN_INTERVAL};

#[test]
#[ignore = "needs a reachable UDP tracker; set UNDERPASS_LIVE_UDP_TRACKER"]
fn a_live_udp_tracker_answers_the_bep15_exchange() {
    let tracker = std::env::var("UNDERPASS_LIVE_UDP_TRACKER")
        .expect("set UNDERPASS_LIVE_UDP_TRACKER to a reachable udp:// announce URL");
    // Big Buck Bunny, which is heavily seeded and widely tracked.
    let mut info_hash = [0u8; 20];
    for (i, chunk) in b"dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c"
        .chunks(2)
        .enumerate()
    {
        info_hash[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
    }
    let mut peer_id = [0u8; 20];
    peer_id[..7].copy_from_slice(b"-UP0100");

    let request = Announce::new(info_hash, peer_id, 6881, 263_000_000);
    let announcer = Announcer::new(request, vec![(tracker.clone(), 0)], 0);

    // A timeout here means the connect handshake or the announce packet was
    // not understood; a refusal still proves both, because the tracker read
    // the packet and answered its transaction id.
    let outcome = announcer
        .announce_once(&tracker)
        .expect("the tracker answered this client's exchange");
    println!(
        "udp outcome: {} peer(s), interval {}, failure {:?}",
        outcome.peers.len(),
        outcome.interval,
        outcome.failure
    );
    assert!(
        outcome.is_failure() || outcome.interval >= MIN_INTERVAL,
        "the tracker answered with a usable outcome: {outcome:?}"
    );
}
