#![no_main]
//! A .torrent file from anywhere: a website, or a peer's metadata.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_core::parse_torrent(data);
    let _ = underpass_core::torrent::needed_layers(data);
    let _ = underpass_core::torrent::info_hash_of(data);
    let _ = underpass_core::torrent::v2_info_hash(data);
});
