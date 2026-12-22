//! The announce URL the client builds is accepted by a real tracker.
//!
//! This test runs only when `UNDERPASS_LIVE_TRACKER` names a reachable tracker. It
//! exists because the hex-versus-raw `info_hash` mistake is invisible to unit
//! tests: a mock tracker will happily accept either. The check that matters is
//! whether a real tracker answers 200 with peers.
//!
//! Ignored by default so the suite stays hermetic.

use underpass_tracker::announce::{query_param, Announce};

/// Announce to `TRACKER_URL` and return the response bytes.
fn live_announce(url: &str) -> Result<Vec<u8>, String> {
    let host = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("")
        .to_string();
    // The authority may or may not carry a port, and the default depends on
    // the scheme.
    let default_port: u16 = if url.starts_with("https") { 443 } else { 80 };
    let (host_name, port) = match host.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(default_port)),
        None => (host.clone(), default_port),
    };

    // A minimal HTTP/1.1 GET, written by hand so the test does not depend on
    // the client's own HTTP client being correct.
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect((host_name.as_str(), port))
        .map_err(|e| format!("connect {host_name}:{port} failed: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .ok();
    // The request line carries the **path**, not the absolute URL. The
    // absolute form is the proxy style and this tracker answers it with
    // `400 Bad Request`, which is an easy way to misdiagnose a correct URL.
    let path = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(_, path)| format!("/{path}"))
        .unwrap_or_else(|| url.to_string());
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Underpass/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        underpass_version::DATE
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;
    let mut body = Vec::new();
    stream
        .read_to_end(&mut body)
        .map_err(|e| format!("read failed: {e}"))?;
    Ok(body)
}

#[test]
#[ignore = "needs a reachable tracker; set UNDERPASS_LIVE_TRACKER"]
fn a_live_tracker_accepts_the_url_this_client_builds() {
    let tracker = std::env::var("UNDERPASS_LIVE_TRACKER")
        .expect("set UNDERPASS_LIVE_TRACKER to a reachable announce URL");
    // Big Buck Bunny, which is heavily seeded and widely tracked.
    let mut info_hash = [0u8; 20];
    for (i, chunk) in b"dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c"
        .chunks(2)
        .enumerate()
    {
        info_hash[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
    }
    let mut peer_id = [0u8; 20];
    peer_id[..7].copy_from_slice(b"-UP0100");

    let announce = Announce::new(info_hash, peer_id, 6881, 263_000_000);
    let url = announce.to_url(&tracker);

    // The URL must carry the raw hash, or the tracker will refuse it.
    assert_eq!(
        query_param(&url, "info_hash").expect("info_hash present"),
        info_hash.to_vec(),
        "the built URL carries the raw info hash"
    );

    let response = live_announce(&url).expect("the announce is sent");
    // The body is bencode, so the bytes are not valid UTF-8; print only the
    // status line, which is ASCII.
    let status_line = response
        .split(|b| *b == b'\r' || *b == b'\n')
        .next()
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .unwrap_or_default();
    println!("status: {status_line}");

    // The status line must be 200, not 400. A 400 here is the hex bug.
    assert!(
        status_line.contains(" 200"),
        "the tracker rejected the announce: {status_line}"
    );

    // And the body must be a bencode dictionary. This tracker leads with the
    // swarm counts, so `complete` is the marker; the client also understands a
    // `peers` field, which some trackers return instead.
    let body_start = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(response.len());
    let body = &response[body_start.min(response.len())..];
    assert!(body.first() == Some(&b'd'), "the body is a bencode dictionary");
    let has_swarm = body.windows(8).any(|w| w == b"complete");
    let has_peers = body.windows(5).any(|w| w == b"peers");
    assert!(
        has_swarm || has_peers,
        "the response carries swarm counts or peers"
    );
    println!("peers/swarm data present; the announce was accepted");
}
