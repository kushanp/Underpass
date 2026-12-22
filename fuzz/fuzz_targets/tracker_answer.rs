#![no_main]
//! An HTTP tracker's announce or scrape body.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_tracker::parse_announce(data);
    let _ = underpass_tracker::parse_scrape(data, &[0x42; 20]);
});
