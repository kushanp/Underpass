//! The DHT driver driven against a real node over loopback (FR-17).
//!
//! A minimal responder stands in for a public DHT node, so the driver's
//! socket, pump, and query loop are exercised end to end without depending on
//! the public network being reachable.

use underpass_dht::protocol::{self, CompactInfo, QueryType};
use underpass_dht::NodeId;
use underpass_engine::{DhtConfig, DhtDriver};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

/// A node that answers every query with one peer.
///
/// It runs on its own thread so the driver, which is synchronous, never shares
/// one with it.
fn spawn_fake_node(peer: SocketAddr) -> (NodeId, SocketAddr, std::thread::JoinHandle<()>) {
    let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .expect("the node binds");
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("a read timeout can be set");
    let addr = socket.local_addr().expect("an address");
    let id = underpass_dht::routing::node_id_for(&addr);
    let id_for_thread = id;
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    if let Ok(protocol::Message::Query { transaction, query, .. }) =
                        protocol::decode(&buf[..n])
                    {
                        let reply = match query {
                            QueryType::GetPeers => protocol::encode_response(
                                transaction,
                                &id_for_thread,
                                &[],
                                &[CompactInfo::Peer(underpass_core::PeerAddr::from_socket(
                                    peer,
                                ))],
                            ),
                            _ => protocol::encode_response(transaction, &id_for_thread, &[], &[]),
                        };
                        socket.send_to(&reply, from).ok();
                    }
                }
                // A timeout is how the loop notices it should stop.
                Err(_) => {
                    if socket.local_addr().is_err() {
                        return;
                    }
                }
            }
        }
    });
    (id, addr, handle)
}

#[test]
fn the_driver_bootstraps_and_discovers_peers() {
    let peer = SocketAddr::from((Ipv4Addr::new(9, 9, 9, 9), 51413));
    let (node_id, node_addr, node) = spawn_fake_node(peer);

    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    driver.start(vec![(
        node_id,
        underpass_core::PeerAddr::from_socket(node_addr),
    )]);
    assert!(driver.is_bootstrapped(), "the bootstrap query went out");
    assert!(driver.socket_error().is_none(), "the socket bound");

    // Give the pump a few rounds to read the response.
    let target = [0x42u8; 20];
    let mut found = Vec::new();
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(20));
        driver.find_peers(&target);
        driver.pump();
        found.extend(driver.take_peers());
        if !found.is_empty() {
            break;
        }
    }
    assert!(
        found.contains(&underpass_core::PeerAddr::from_socket(peer)),
        "the DHT discovered the peer: {found:?}"
    );

    let stats = driver.stats();
    assert!(stats.nodes_known >= 1, "the node is in the table");
    assert_eq!(stats.malformed_dropped, 0, "nothing malformed arrived");

    driver.shutdown();
    drop(node);
}

#[test]
fn a_disabled_driver_never_starts() {
    let mut driver = DhtDriver::disabled();
    assert!(!driver.is_enabled());
    driver.start(vec![]);
    assert!(!driver.is_bootstrapped(), "a disabled DHT does not bootstrap");
    // Pumping is a no-op rather than a panic.
    driver.pump();
    assert!(driver.take_peers().is_empty());
    driver.shutdown();
}

#[test]
fn a_driver_with_no_bootstrap_nodes_reports_clearly() {
    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    driver.start(vec![]);
    assert!(!driver.is_bootstrapped(), "nothing to bootstrap from");
    // The socket still bound, so a later bootstrap can use it.
    assert!(driver.socket_error().is_none());
    driver.shutdown();
}

#[test]
fn a_lookup_before_the_bootstrap_finds_nothing() {
    // Without a routing table a get_peers would go nowhere, so the driver
    // refuses rather than emitting a query to nobody.
    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: false,
        ..Default::default()
    });
    driver.find_peers(&[0x42u8; 20]);
    driver.pump();
    assert!(driver.take_peers().is_empty());
    assert!(!driver.is_bootstrapped());
    driver.shutdown();
}

#[test]
fn a_taken_port_is_reported_but_not_fatal() {
    // Occupy the port on the same wildcard address the driver binds, so the
    // second bind really does fail. The client can still query the DHT, so this
    // must not be fatal.
    let occupant = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).unwrap();
    let taken = occupant.local_addr().unwrap().port();

    let mut driver = DhtDriver::new(DhtConfig {
        port: taken,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    driver.start(vec![]);
    assert!(
        driver.socket_error().is_some(),
        "the bind failure is recorded for the log"
    );
    // The driver is still usable for queries.
    driver.pump();
    driver.shutdown();
}

#[test]
fn shutdown_releases_the_socket() {
    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    driver.start(vec![]);
    driver.shutdown();
    // Pumping after shutdown is harmless.
    driver.pump();
}

#[test]
fn starting_twice_does_not_rebind() {
    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    driver.start(vec![]);
    let first = driver.node_id();
    driver.start(vec![]);
    assert_eq!(driver.node_id(), first, "the driver's identity is stable");
    driver.shutdown();
}

#[test]
fn a_second_start_after_shutdown_works() {
    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    driver.start(vec![]);
    driver.shutdown();
    driver.start(vec![]);
    assert!(driver.socket_error().is_none(), "the socket rebinds cleanly");
    driver.shutdown();
}

/// The counter the engine uses to show discovery progress stays readable.
#[test]
fn stats_start_at_zero_and_track_nodes() {
    let peer = SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 1));
    let (node_id, node_addr, node) = spawn_fake_node(peer);
    let mut driver = DhtDriver::new(DhtConfig {
        port: 0,
        enabled: true,
        listen: true,
        ..Default::default()
    });
    let before = driver.stats();
    assert_eq!(before.nodes_known, 0);
    driver.start(vec![(
        node_id,
        underpass_core::PeerAddr::from_socket(node_addr),
    )]);
    let after = driver.stats();
    assert!(after.nodes_known >= 1, "the bootstrap node is known");
    assert!(after.bootstrapped);
    driver.shutdown();
    drop(node);
}
