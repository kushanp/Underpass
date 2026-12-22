#![no_main]
//! Any bytes through the bencode decoder.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_core::bencode::decode(data);
    let _ = underpass_core::bencode::decode_dict(data);
});
