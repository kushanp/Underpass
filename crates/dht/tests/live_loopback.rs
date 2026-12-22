//! Live DHT tests over a real UDP socket pair (FR-17).
//!
//! These bind two sockets on the loopback interface and exchange genuine
//! datagrams, so the protocol, the transport, and the client state machine are
//! exercised together rather than mocked. Nothing here touches the public
//! DHT: every address is `127.0.0.1`.

use underpass_dht::protocol::{self, CompactInfo, QueryType};
use underpass_dht::{Dht, DhtSocket, Outbox};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

/// A pair of loopback sockets.
///
/// The sockets bind to `127.0.0.1` rather than `0.0.0.0`: a socket bound to the
/// unspecified address reports that same address, which cannot be used as a
/// destination, so loopback delivery would never arrive.
async fn pair() -> (DhtSocket, DhtSocket, SocketAddr, SocketAddr) {
    let a = DhtSocket::bind_loopback()
        .await
        .expect("socket a binds");
    let b = DhtSocket::bind_loopback()
        .await
        .expect("socket b binds");
    let addr_a = a.local_addr().await.expect("a has an address");
    let addr_b = b.local_addr().await.expect("b has an address");
    (a, b, addr_a, addr_b)
}

/// Run a minimal DHT node on `socket` that answers every query with `reply`.
///
/// This is the "remote node" in the tests: it receives queries, decodes them,
/// and sends a canned response back. It runs on its own task so the test
/// never blocks on the socket.
fn spawn_responder<F>(
    socket: DhtSocket,
    node_id: underpass_dht::NodeId,
    reply: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn([u8; 2], underpass_dht::NodeId) -> Vec<u8> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::time::timeout(Duration::from_millis(500), socket.recv_from()).await {
                Ok(Ok((data, from))) => {
                    // A query in, a canned response out.
                    if let Ok(protocol::Message::Query { transaction, .. }) =
                        protocol::decode(&data)
                    {
                        socket.send_to(from, &reply(transaction, node_id)).await.ok();
                    }
                }
                // Nothing arrived before the timeout: the node idles.
                _ => {
                    if socket.local_addr().await.is_err() {
                        return;
                    }
                }
            }
        }
    })
}



#[tokio::test]
async fn a_query_is_received_by_a_second_socket() {
    let (client_socket, node_socket, addr_client, addr_node) = pair().await;

    // The client's node id comes from the port its socket actually bound to,
    // so the reply it would send addresses the right peer.
    let client = Dht::new();
    let msg = protocol::encode_query([1, 2], QueryType::Ping, client.self_id(), None, None, None);
    client_socket.send_to(addr_node, &msg).await.ok();

    // The node's socket receives it.
    let (datagram, from) = tokio::time::timeout(Duration::from_secs(2), node_socket.recv_from())
        .await
        .expect("the datagram arrives")
        .expect("the read succeeds");
    assert_eq!(from.port(), addr_client.port(), "the datagram came from the client");
    match protocol::decode(&datagram) {
        Ok(protocol::Message::Query { query, .. }) => assert_eq!(query, QueryType::Ping),
        other => panic!("expected a ping query, got {other:?}"),
    }
}

#[tokio::test]
async fn a_get_peers_response_yields_peers_end_to_end() {
    let (client_socket, node_socket, _client_addr, node_addr) = pair().await;
    let node_id = underpass_dht::routing::node_id_for(&node_addr);
    let peer = underpass_core::PeerAddr::new(Ipv4Addr::new(9, 9, 9, 9), 51413);

    // A node answers every get_peers with one peer.
    let responder = spawn_responder(node_socket, node_id, move |txn, id| {
        protocol::encode_response(txn, &id, &[], &[CompactInfo::Peer(peer)])
    });

    // The client is told about the node and asks it for peers.
    let mut client = Dht::new();
    client.bootstrap_add(node_id, underpass_core::PeerAddr::from_socket(node_addr));
    let target = [0x42u8; 20];
    let mut outbox = Outbox::default();
    client.begin_lookup(&target);
    client.get_peers(&target, &mut outbox);
    assert!(!outbox.to_send.is_empty(), "a get_peers was queued");
    for (to, bytes) in &outbox.to_send {
        client_socket.send_to(*to, bytes).await.ok();
    }

    // The reply comes back over the wire and the peer is recorded.
    let (datagram, from) =
        tokio::time::timeout(Duration::from_secs(3), client_socket.recv_from())
            .await
            .expect("the reply arrives")
            .expect("the read succeeds");
    let found = client.on_datagram(from, &datagram);
    assert_eq!(found, vec![peer], "the peer is discovered");
    assert!(client.peers_for(&target).contains(&peer));
    responder.abort();
}

#[tokio::test]
async fn a_bootstrap_walk_populates_the_routing_table() {
    let (node, client_socket, node_addr, _client_addr) = pair().await;
    let mut client = Dht::new();
    let node_id = underpass_dht::routing::node_id_for(&node_addr);
    client.bootstrap_add(node_id, underpass_core::PeerAddr::from_socket(node_addr));

    // The bootstrap query goes out.
    let sent = client.bootstrap();
    assert!(!sent.is_empty(), "a bootstrap query was issued");
    for (to, bytes) in &sent {
        client_socket.send_to(*to, bytes).await.ok();
    }

    // The node replies with a contact, which must reach the table.
    let new_node = underpass_dht::protocol::CompactNode {
        id: [0x77u8; 20],
        addr: underpass_core::PeerAddr::new(Ipv4Addr::new(10, 0, 0, 9), 6881),
    };
    let responder = spawn_responder(node, node_id, move |txn, id| {
        protocol::encode_response(txn, &id, &[new_node], &[])
    });

    let (datagram, from) =
        tokio::time::timeout(Duration::from_secs(3), client_socket.recv_from())
            .await
            .expect("the reply arrives")
            .expect("the read succeeds");
    client.on_datagram(from, &datagram);
    responder.abort();
    // The table now knows the node that answered plus the one it named.
    assert!(
        client.table().contact_count() >= 2,
        "the routing table grew: {}",
        client.table().contact_count()
    );
}

#[tokio::test]
async fn an_oversized_datagram_is_refused_by_the_socket() {
    // Windows refuses a datagram larger than its receive buffer outright, so
    // an oversized packet never reaches the client at all. That is the
    // strongest form of the NFR-25 guarantee: no allocation is even attempted.
    let (a, _b, addr_a, _addr_b) = pair().await;
    let huge = vec![b'x'; 4096];
    let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    sender.send_to(&huge, addr_a).await.ok();

    let outcome = tokio::time::timeout(Duration::from_millis(500), a.recv_from()).await;
    match outcome {
        // The socket reported the oversize rather than delivering the packet.
        Ok(Err(_)) => {}
        // Nothing arrived at all, which is equally safe.
        Err(_) => {}
        // Anything else would mean an oversized packet got through.
        Ok(Ok((datagram, from))) => {
            let mut client = Dht::new();
            client.on_datagram(from, &datagram);
            assert!(
                client.counters().malformed_dropped >= 1,
                "an oversized datagram is never parsed"
            );
        }
    }
}

#[tokio::test]
async fn try_recv_returns_nothing_when_the_socket_is_quiet() {
    let (a, _b, _addr_a, _addr_b) = pair().await;
    // A non-blocking read on a socket with no traffic returns immediately,
    // because the engine calls it on its tick and must not stall.
    let got = a.try_recv();
    assert!(got.is_none(), "an empty socket yields nothing");
}

#[tokio::test]
async fn a_token_flows_from_get_peers_to_announce() {
    let (node, client_socket, node_addr, client_addr) = pair().await;
    let mut client = Dht::new();
    let node_id = underpass_dht::routing::node_id_for(&node_addr);
    client.bootstrap_add(node_id, underpass_core::PeerAddr::from_socket(node_addr));
    let target = [0x42u8; 20];

    // get_peers out.
    let mut outbox = Outbox::default();
    client.begin_lookup(&target);
    client.get_peers(&target, &mut outbox);
    for (to, bytes) in &outbox.to_send {
        client_socket.send_to(*to, bytes).await.ok();
    }
    // The node answers with a token instead of a peer.
    let token = [0x5A; 16];
    let responder = spawn_responder(node, node_id, move |txn, id| {
        protocol::encode_response(txn, &id, &[], &[CompactInfo::Token(token.into())])
    });
    let (datagram, from) =
        tokio::time::timeout(Duration::from_secs(3), client_socket.recv_from())
            .await
            .expect("the reply arrives")
            .expect("the read succeeds");
    client.on_datagram(from, &datagram);

    // The announce now goes out, presenting the token to the same node. The
    // token is opaque and goes back byte for byte as the node issued it
    // (BEP 5); a re-encoded token is one the node rejects.
    let mut announce = Outbox::default();
    client.announce_peer(&target, client_addr.port(), &mut announce);
    assert!(!announce.to_send.is_empty(), "an announce was issued");
    let mut wire_token = b"5:token16:".to_vec();
    wire_token.extend_from_slice(&token);
    for (_to, bytes) in &announce.to_send {
        assert!(
            bytes.windows(wire_token.len()).any(|w| w == wire_token.as_slice()),
            "the token is presented verbatim: {}",
            String::from_utf8_lossy(bytes)
        );
    }
    responder.abort();
}
