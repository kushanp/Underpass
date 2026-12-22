#![no_main]
//! A local service discovery announcement.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_core::lsd::decode(data);
});
