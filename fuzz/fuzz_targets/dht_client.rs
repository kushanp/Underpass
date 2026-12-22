#![no_main]
//! A DHT datagram from a node we queried, into the client.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let from: std::net::SocketAddr = "81.9.9.9:6881".parse().unwrap();
    let mut d = underpass_dht::Dht::with_id([0x10; 20]);
    d.bootstrap_add([0x33; 20], underpass_core::PeerAddr::from_socket(from));
    let _ = d.bootstrap();
    let _ = d.on_datagram_for(from, data);
    d.tick(&mut underpass_dht::Outbox::default());
});
