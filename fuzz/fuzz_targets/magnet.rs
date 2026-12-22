#![no_main]
//! A magnet link, as pasted or passed on the command line.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = underpass_core::torrent::parse_magnet(text);
    }
});
