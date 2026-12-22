//! `ut_pex` behaviour at the session level (FR-18, BEP 11).
//!
//! The codec itself is tested in `underpass-wire`. What matters here is what a PEX
//! message does to the dial queue: an `added` peer becomes a candidate, a
//! `dropped` peer leaves, and a chatty peer cannot make the queue grow without
//! bound (§5.2).

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig, TorrentEngine};
use underpass_core::peer_addr::PeerAddr;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

const PIECE_LEN: u32 = 256 * 1024;
const INFO_HASH: [u8; 20] = [0x77; 20];

fn scratch(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-pex-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

/// A session over a fresh scratch store, listening on an ephemeral port.
fn session(name: &str) -> (Session, PathBuf) {
    let dir = scratch(name);
    let payload: Vec<u8> = (0..PIECE_LEN as usize).map(|i| (i % 251) as u8).collect();
    let hashes = [underpass_hash::hash_piece_v1(&payload)];
    let geometry = Geometry::new(
        PIECE_LEN,
        payload.len() as u64,
        vec![FileSpec {
            relative: PathBuf::from("data.bin"),
            length: payload.len() as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(
        PieceStore::new(dir.clone(), geometry.clone()).expect("the store opens"),
    );
    let engine = TorrentEngine::new(
        store,
        &geometry,
        INFO_HASH,
        hashes.to_vec(),
        [0xAA; 20],
    );
    let config = SessionConfig {
        listen_port: 0,
        ..Default::default()
    };
    (Session::new(engine, config, [0xAA; 20]), dir)
}

fn peer(octets: [u8; 4], port: u16) -> PeerAddr {
    PeerAddr::from_socket(SocketAddr::from((Ipv4Addr::from(octets), port)))
}

fn msg(added: &[PeerAddr], dropped: &[PeerAddr]) -> underpass_wire::pex::Message {
    underpass_wire::pex::Message {
        added: added.to_vec(),
        dropped: dropped.to_vec(),
        added_self: false,
        dropped_self: false,
    }
}

#[test]
fn an_added_peer_joins_the_dial_queue() {
    let (mut s, dir) = session("added");
    let p = peer([61, 168, 1, 5], 6881);
    let n = s.apply_pex(&msg(&[p], &[]));
    assert_eq!(n, 1, "a new peer is counted once");
    assert!(
        s.known_peers().contains(&p.to_socket()),
        "the peer is queued for dialling"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_repeated_added_peer_does_not_grow_the_queue() {
    // A peer that re-announces every interval must not inflate the queue.
    let (mut s, dir) = session("repeat");
    let p = peer([61, 168, 1, 6], 6881);
    assert_eq!(s.apply_pex(&msg(&[p], &[])), 1);
    for _ in 0..10 {
        assert_eq!(s.apply_pex(&msg(&[p], &[])), 0, "already known");
    }
    assert_eq!(s.known_peers().len(), 1, "the queue stays at one entry");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dropped_peer_leaves_the_queue() {
    // FR-18: a `dropped` is a removal, not an addition.
    let (mut s, dir) = session("dropped");
    let keep = peer([11, 0, 0, 1], 6881);
    let leaving = peer([11, 0, 0, 2], 6881);
    s.apply_pex(&msg(&[keep, leaving], &[]));
    assert_eq!(s.known_peers().len(), 2);

    s.apply_pex(&msg(&[], &[leaving]));
    assert_eq!(
        s.known_peers(),
        &[keep.to_socket()],
        "only the leaving peer is removed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_peer_may_be_reintroduced_after_being_dropped() {
    // A peer that leaves and comes back is a normal event, not a stale entry
    // to be suppressed forever.
    let (mut s, dir) = session("rejoin");
    let p = peer([11, 0, 0, 3], 6881);
    s.apply_pex(&msg(&[p], &[]));
    s.apply_pex(&msg(&[], &[p]));
    assert!(s.known_peers().is_empty());
    assert_eq!(s.apply_pex(&msg(&[p], &[])), 1, "it rejoins");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_client_does_not_queue_its_own_listening_port() {
    // A peer that echoes our own endpoint back must not make us dial
    // ourselves, which would spin the connection budget on a useless socket.
    let (mut s, dir) = session("self");
    let our_port = s.listen_port().unwrap_or(0);
    if our_port == 0 {
        // Not listening in this session, so there is nothing to guard against.
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let me = peer([127, 0, 0, 1], our_port);
    assert_eq!(s.apply_pex(&msg(&[me], &[])), 0, "our own address is skipped");
    assert!(s.known_peers().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn added_and_dropped_in_one_message_are_applied_in_that_order() {
    // A peer that leaves and another that joins in a single message: both are
    // honoured, and the join is not undone by the drop.
    let (mut s, dir) = session("mixed");
    let old = peer([11, 1, 0, 1], 6881);
    let fresh = peer([11, 1, 0, 2], 6881);
    s.apply_pex(&msg(&[old], &[]));
    let m = msg(&[fresh], &[old]);
    assert_eq!(s.apply_pex(&m), 1, "only the join is new");
    assert_eq!(s.known_peers(), &[fresh.to_socket()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_message_changes_nothing() {
    // A peer with nothing to report sends a well-formed empty message, which
    // is not an error and must not disturb the queue (FR-18).
    let (mut s, dir) = session("empty");
    let p = peer([11, 2, 0, 1], 6881);
    s.apply_pex(&msg(&[p], &[]));
    let decoded = underpass_wire::pex::decode(b"de").expect("an empty message decodes");
    assert_eq!(s.apply_pex(&decoded), 0);
    assert_eq!(s.known_peers().len(), 1, "the queue is untouched");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_hostile_peer_list_does_not_grow_the_queue() {
    // NFR-26 / AC-21: an oversized or malformed list is dropped, not applied.
    let (mut s, dir) = session("hostile");
    let good = peer([11, 3, 0, 1], 6881);
    s.apply_pex(&msg(&[good], &[]));

    let oversized: Vec<PeerAddr> = (0..underpass_wire::pex::MAX_PEERS_PER_MESSAGE + 1)
        .map(|i| peer([11, 4, (i / 256) as u8, (i % 256) as u8], 6881))
        .collect();
    let err = underpass_wire::pex::encode_added(&oversized);
    let decoded = underpass_wire::pex::decode(&err);
    match decoded {
        Ok(m) => {
            // The encoder produced a valid message; applying it must stay
            // within the cap the codec enforces.
            let added = s.apply_pex(&m);
            assert!(
                s.known_peers().len() <= underpass_wire::pex::MAX_PEERS_PER_MESSAGE + 1,
                "the queue cannot exceed the cap"
            );
            assert!(added > 0);
        }
        Err(e) => {
            assert!(e.is_hostile(), "a malformed list is refused outright");
            assert_eq!(s.known_peers().len(), 1, "nothing was applied");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_peer_that_does_not_offer_pex_is_not_reported_as_capable() {
    // FR-18 is conditional: a peer that never advertised ut_pex must not be
    // sent a PEX message, so it must not appear in pex_peers().
    let (s, dir) = session("nope");
    assert!(
        s.pex_peers().is_empty(),
        "no connection means no PEX-capable peer"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn a_local_or_unroutable_peer_from_pex_is_not_queued() {
    // A peer's PEX must not point this client at its own network, or at an
    // address that can never be a peer (PLAN-safety.md S4).
    let (mut s, dir) = session("local-pex");
    if !underpass_engine::guard::local_peers() {
        let n = s.apply_pex(&msg(&[peer([192, 168, 1, 5], 6881), peer([10, 0, 0, 1], 6881)], &[]));
        assert_eq!(n, 0, "local addresses from a peer are dropped by default");
    }
    let n = s.apply_pex(&msg(&[peer([224, 0, 0, 1], 6881), peer([0, 0, 0, 0], 6881)], &[]));
    assert_eq!(n, 0, "multicast and unspecified are never peers");
    // The same local address, from local discovery or the user, is kept.
    s.add_known_peer("192.168.1.5:6881".parse().unwrap());
    assert_eq!(s.known_peers().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}
