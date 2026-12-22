#![no_main]
//! A blocklist's text.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_plugin_ip_filter::parse(&String::from_utf8_lossy(data));
});
