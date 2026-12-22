#![no_main]
//! A uTP datagram header.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(h) = underpass_wire::utp::decode(data) {
        let _ = h.encoded_len();
    }
});
