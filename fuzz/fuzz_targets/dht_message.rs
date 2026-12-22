#![no_main]
//! A DHT datagram.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_dht::protocol::decode(data);
});
