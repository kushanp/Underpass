//! Mutated DHT datagrams never panic the decoder or the client, and never
//! grow its state past its bounds (NFR-25, PLAN-safety.md S7).
//!
//! Every message kind this client reads, encoded, then put through a seeded
//! loop of byte flips, truncations and inserted and removed spans. The same
//! inputs go to the client with queries in flight, so a mutated answer
//! reaches the routing table and the lookup code, not only the parser.

use std::net::SocketAddr;
use underpass_core::PeerAddr;
use underpass_dht::protocol::{self, CompactInfo, CompactNode, QueryType, TokenValue};
use underpass_dht::{Dht, Outbox};

/// A seeded mutator: xorshift64, so a failure names the seed that made it.
struct Mutator(u64);

impl Mutator {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut data = seed.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(6) {
                0 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] ^= 1 << self.below(8);
                }
                1 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] = [0, 0xFF, b':', b'e', b'i', b'l', b'd', b'9'][self.below(8)];
                }
                2 => {
                    let at = self.below(data.len() + 1);
                    data.truncate(at);
                }
                3 => {
                    let at = self.below(data.len() + 1);
                    let n = 1 + self.below(16);
                    let byte = self.next() as u8;
                    data.splice(at..at, std::iter::repeat_n(byte, n));
                }
                4 if !data.is_empty() => {
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(32)).min(data.len());
                    data.drain(at..end);
                }
                _ if !data.is_empty() => {
                    // A span repeated: a duplicate key, a nested container.
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(24)).min(data.len());
                    let span = data[at..end].to_vec();
                    data.splice(at..at, span);
                }
                _ => {}
            }
        }
        data
    }
}

const ROUNDS: usize = 3000;

fn node(n: u8) -> CompactNode {
    CompactNode { id: [n; 20], addr: PeerAddr::new(std::net::Ipv4Addr::new(81, n, 0, 1), 6881) }
}

fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let token = TokenValue::from_slice(b"tok3n").unwrap();
    let mut with_ip = b"d2:ip6:".to_vec();
    with_ip.extend_from_slice(&[81, 2, 3, 4, 0x1A, 0xE1]);
    with_ip.extend_from_slice(b"1:rd2:id20:");
    with_ip.extend_from_slice(&[0x60; 20]);
    with_ip.extend_from_slice(b"e1:t2:aa1:y1:re");
    vec![
        ("ping", protocol::encode_query(*b"aa", QueryType::Ping, &[1; 20], None, None, None)),
        ("get_peers", protocol::encode_query(*b"aa", QueryType::GetPeers, &[1; 20], Some(&[2; 20]), None, None)),
        ("announce", protocol::encode_query(*b"aa", QueryType::AnnouncePeer, &[1; 20], Some(&[2; 20]), Some(6881), Some(b"tok"))),
        ("nodes", protocol::encode_response(*b"aa", &[3; 20], &[node(1), node(2), node(3)], &[])),
        (
            "values",
            protocol::encode_response(
                *b"aa",
                &[3; 20],
                &[],
                &[CompactInfo::Peer(PeerAddr::new(std::net::Ipv4Addr::new(9, 9, 9, 9), 51413)), CompactInfo::Token(token)],
            ),
        ),
        ("error", protocol::encode_error(*b"aa", 201, "generic error")),
        ("ip", with_ip),
    ]
}

#[test]
fn mutated_dht_messages_never_panic_the_decoder() {
    for (salt, (name, seed)) in seeds().into_iter().enumerate() {
        let mut m = Mutator(0x51_7C_C1_B7_27_22_0A_95 ^ salt as u64);
        for round in 0..ROUNDS {
            let input = m.mutate(&seed);
            let result = std::panic::catch_unwind(|| protocol::decode(&input));
            assert!(result.is_ok(), "{name} round {round}: {input:?}");
        }
    }
}

#[test]
fn mutated_answers_never_panic_the_client_or_grow_it() {
    let from: SocketAddr = "81.9.9.9:6881".parse().unwrap();
    let mut d = Dht::with_id([0x10; 20]);
    d.bootstrap_add([0x33; 20], PeerAddr::from_socket(from));
    let target = [0x44; 20];
    let mut sent = 0usize;
    for (salt, (name, seed)) in seeds().into_iter().enumerate() {
        let mut m = Mutator(0xD1B5_4A32_D192_ED03 ^ salt as u64);
        for round in 0..ROUNDS {
            // Keep a query in flight to `from` and answer it with the
            // query's own transaction, so the mutated body is read past the
            // transaction check.
            d.begin_lookup(&target);
            let mut out = Outbox::default();
            d.get_peers(&target, &mut out);
            sent += out.to_send.len();
            let txn = d.last_transaction_sent();
            let mut input = m.mutate(&seed);
            if let Some(at) = input.windows(5).position(|w| w == b"1:t2:") {
                if at + 7 <= input.len() {
                    input[at + 5..at + 7].copy_from_slice(&txn);
                }
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.on_datagram_for(from, &input)));
            assert!(result.is_ok(), "{name} round {round}: {input:?}");
            d.tick(&mut Outbox::default());
        }
    }
    assert!(sent > 0, "queries went out, so answers were matched");
    assert!(d.table().contact_count() <= underpass_dht::routing::BUCKET_SIZE * underpass_dht::routing::MAX_BUCKETS);
    assert!(d.peers_for(&target).len() <= 500);
}
