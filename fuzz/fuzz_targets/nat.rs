#![no_main]
//! A router's NAT-PMP or UPnP answer.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_nat::pmp::decode(data);
    let _ = underpass_nat::pmp::decode_request(data);
    let _ = underpass_nat::igd::parse_ssdp_response(data);
    let _ = underpass_nat::igd::parse_description(data);
    let _ = underpass_nat::igd::parse_status(data);
    let _ = underpass_nat::igd::parse_external_ip(data);
    let _ = underpass_nat::igd::is_fault(data);
});
