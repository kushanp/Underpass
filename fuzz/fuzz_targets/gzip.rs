#![no_main]
//! A gzip body, from a tracker or a blocklist URL.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_tracker::http::decompress_gzip(data, 1 << 22);
});
