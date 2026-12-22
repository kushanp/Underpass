#![no_main]
//! The 68-byte BitTorrent handshake a peer sends first.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_wire::parse_handshake(data);
});
