#![no_main]
//! A run of uTP datagrams into one accepted connection; the first byte of
//! each chunk is its length.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    use std::time::{Duration, Instant};
    let peer: std::net::SocketAddr = "81.2.3.4:6881".parse().unwrap();
    let mut now = Instant::now();
    let mut conn = underpass_wire::utp_conn::Connection::accept(peer, 1000, 500, now);
    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let n = (len as usize).min(tail.len());
        let (packet, next) = tail.split_at(n);
        now += Duration::from_millis(u64::from(len % 64));
        let _ = conn.on_datagram(packet, now);
        let _ = conn.poll(now);
        rest = next;
    }
});
