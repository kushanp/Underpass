#![no_main]
//! A peer-wire frame body, as a connection reads it.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_wire::decode_body(data);
    if data.len() >= 4 {
        let _ = underpass_wire::read_length([data[0], data[1], data[2], data[3]], 1 << 20);
    }
});
