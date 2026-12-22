//! Mutated router answers never panic the NAT-PMP and UPnP parsers
//! (NFR-25, PLAN-safety.md S7). A router is on the local network, but any
//! host there can answer an SSDP search.

use std::net::Ipv4Addr;
use underpass_nat::{igd, pmp};

const SPECIAL: &[u8] = &[0, 0xFF, b'<', b'>', b'/', b':', b'\r', b'\n', b'"'];

/// A seeded mutator: xorshift64, so a failure names the seed that made it.
struct Mutator(u64);

impl Mutator {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut data = seed.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(6) {
                0 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] ^= 1 << self.below(8);
                }
                1 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] = SPECIAL[self.below(SPECIAL.len())];
                }
                2 => {
                    let at = self.below(data.len() + 1);
                    data.truncate(at);
                }
                3 => {
                    let at = self.below(data.len() + 1);
                    let n = 1 + self.below(16);
                    let byte = self.next() as u8;
                    data.splice(at..at, std::iter::repeat_n(byte, n));
                }
                4 if !data.is_empty() => {
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(32)).min(data.len());
                    data.drain(at..end);
                }
                _ if !data.is_empty() => {
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(24)).min(data.len());
                    let span = data[at..end].to_vec();
                    data.splice(at..at, span);
                }
                _ => {}
            }
        }
        data
    }
}

/// Run `parse` on `rounds` mutations of `seed`; a panic names the input.
fn run(name: &str, seed: &[u8], salt: u64, rounds: usize, parse: &dyn Fn(&[u8])) {
    let mut m = Mutator(0x9E37_79B9_7F4A_7C15 ^ salt);
    for round in 0..rounds {
        let input = m.mutate(seed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse(&input)));
        assert!(result.is_ok(), "{name} round {round}: {:?}", String::from_utf8_lossy(&input));
    }
}

#[test]
fn mutated_nat_pmp_answers_never_panic() {
    let seeds = [
        pmp::encode_external_address_response(pmp::ResultCode::Success, 1000, Ipv4Addr::new(81, 2, 3, 4)),
        pmp::encode_map_response(pmp::Protocol::Tcp, pmp::ResultCode::Success, 1000, 6881, 6881, 7200),
    ];
    for (salt, seed) in seeds.iter().enumerate() {
        run("pmp", seed, salt as u64, 4000, &|input| {
            let _ = pmp::decode(input);
            let _ = pmp::decode_request(input);
        });
    }
}

#[test]
fn mutated_upnp_answers_never_panic() {
    let ssdp = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLOCATION: http://192.168.1.1:5000/rootDesc.xml\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n".to_vec();
    let description = br#"<?xml version="1.0"?><root><device><deviceList><device><deviceList><device><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/ctl/IPConn</controlURL></service></serviceList></device></deviceList></device></deviceList></device></root>"#.to_vec();
    let soap = b"HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\n\r\n<s:Envelope><s:Body><u:GetExternalIPAddressResponse><NewExternalIPAddress>81.2.3.4</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>".to_vec();
    let fault = b"HTTP/1.1 500 Internal Server Error\r\n\r\n<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>718</errorCode><errorDescription>ConflictInMappingEntry</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>".to_vec();
    for (salt, seed) in [ssdp, description, soap, fault].iter().enumerate() {
        run("upnp", seed, 50 + salt as u64, 3000, &|input| {
            let _ = igd::parse_ssdp_response(input);
            let _ = igd::parse_description(input);
            let _ = igd::parse_status(input);
            let _ = igd::parse_external_ip(input);
            let _ = igd::is_fault(input);
        });
    }
}
