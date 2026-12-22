//! The client announces to a live tracker and folds the peers in (FR-20, FR-25).
//!
//! This is the check a mock tracker cannot make: the URL, the HTTP framing, the
//! response decoding, and the peer hand-off all have to work against a real
//! swarm. It needs a reachable tracker, so it is ignored by default.
//!
//! Run with `UNDERPASS_LIVE_TRACKER` set:
//!   UNDERPASS_LIVE_TRACKER=http://tracker.opentrackr.org:1337/announce \
//!     cargo test -p underpass --test live_announce -- --ignored --nocapture

use underpass_tracker::announcer::{parse_announce_body, Announcer};
use underpass_tracker::announce::Announce;

/// The torrent under test: Big Buck Bunny by default, overridable with
/// `UNDERPASS_INFO_HASH` so a fresher release can be announced.
fn target() -> Announce {
    let hex = std::env::var("UNDERPASS_INFO_HASH")
        .unwrap_or_else(|_| "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c".to_string());
    let mut info_hash = [0u8; 20];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        info_hash[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
    }
    let mut peer_id = [0u8; 20];
    peer_id[..7].copy_from_slice(b"-UP0100");
    Announce::new(info_hash, peer_id, 6881, 263_000_000)
}

#[test]
#[ignore = "needs a reachable tracker; set UNDERPASS_LIVE_TRACKER"]
fn the_client_announces_to_a_live_tracker_and_gets_peers() {
    let tracker =
        std::env::var("UNDERPASS_LIVE_TRACKER").expect("set UNDERPASS_LIVE_TRACKER to an announce URL");

    let announcer = Announcer::new(
        target(),
        vec![(tracker.clone(), 0)],
        0,
    );
    assert!(announcer.has_trackers());
    assert!(announcer.due().contains(&tracker), "the tracker is due now");

    let outcome = announcer
        .announce_once(&tracker)
        .expect("the announce succeeds");

    println!("--- live announce ---");
    println!("seeds   : {:?}", outcome.seeds);
    println!("leechers: {:?}", outcome.leechers);
    println!("interval: {}s", outcome.interval);
    println!("peers   : {}", outcome.peers.len());
    for p in outcome.peers.iter().take(5) {
        println!("   {p}");
    }
    if let Some(f) = &outcome.failure {
        println!("failure : {f}");
    }
    if let Some(w) = &outcome.warning {
        println!("warning : {w}");
    }

    assert!(!outcome.is_failure(), "the tracker refused: {:?}", outcome.failure);
    // A heavily seeded torrent must return peers, otherwise the announce
    // decoded something other than a peer list.
    assert!(
        !outcome.peers.is_empty(),
        "the tracker returned no peers, so the announce did not work"
    );
    // Every peer must be a usable address.
    for p in &outcome.peers {
        assert!(p.parse::<std::net::SocketAddr>().is_ok(), "bad peer {p}");
    }
    assert_eq!(announcer.counters().announces_sent, 0, "counters are for run()");
}

#[test]
#[ignore = "needs a reachable tracker; set UNDERPASS_LIVE_TRACKER"]
fn a_live_response_decodes_through_the_client_parser() {
    let tracker =
        std::env::var("UNDERPASS_LIVE_TRACKER").expect("set UNDERPASS_LIVE_TRACKER to an announce URL");
    let request = target();
    let url = request.to_url(&tracker);
    let response = underpass_tracker::http_get(&url).expect("the request succeeds");
    assert_eq!(response.status, 200, "the tracker accepted the announce");
    let outcome = parse_announce_body(&response.body).expect("the body parses");
    println!(
        "parsed: {} peer(s), complete={:?}, incomplete={:?}",
        outcome.peers.len(),
        outcome.seeds,
        outcome.leechers
    );
    assert!(!outcome.peers.is_empty());
}
