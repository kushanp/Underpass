#![no_main]
//! The Diffie-Hellman public key an encrypting peer sends first.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let ours = underpass_wire::mse::KeyExchange::from_private(&[7; 20]);
    let _ = ours.secret(data);
});
