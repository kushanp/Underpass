#![no_main]
//! Extension payloads: the BEP 10 handshake, ut_metadata and ut_pex.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = underpass_wire::metadata::decode(data);
    let _ = underpass_wire::metadata::decode_handshake(data);
    let _ = underpass_wire::metadata::decode_listen_port(data);
    let _ = underpass_wire::metadata::info_dict_range(data);
    let _ = underpass_wire::pex::decode(data);
    let _ = underpass_wire::pex::handshake_id(data);
});
