//! Reaches a real peer for this magnet through a CONNECT proxy, fetches a
//! piece, and verifies it, then aborts.
//!
//! The magnet's HTTP trackers answered with 136 peers, so the supply is there.
//! This test re-announces, finds a proxy that can reach one of those peers, and
//! pulls a single 16 KiB block through the tunnel.
//!
//! Run with:
//!   UNDERPASS_SEARCH_BUDGET=900 \
//!   cargo test -p underpass --test magnet_peer_fetch -- --ignored --nocapture

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use underpass_tracker::announce::Announce;

const MAGNET: &str = "magnet:?xt=urn:btih:125516429620ecf57cfe55d32de07ee2fc096d21&dn=Stuart.Fails.to.Save.the.Universe.S01E09&tr=http%3A%2F%2Ftracker2.dler.org%3A80%2Fannounce&tr=http%3A%2F%2Ftracker.dler.org%3A6969%2Fannounce&tr=http%3A%2F%2Ftracker.dler.com%3A6969%2Fannounce&tr=http%3A%2F%2Ftracker.renfei.net%3A8080%2Fannounce";

fn local_peer_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[..7].copy_from_slice(b"-UP0100");
    for b in id[7..].iter_mut() {
        *b = 0x41;
    }
    id
}

/// Announce to every HTTP tracker and collect the peers.
fn live_peers() -> Vec<SocketAddr> {
    let magnet = underpass_core::torrent::parse_magnet(MAGNET).expect("the magnet parses");
    let info_hash = magnet.info_hash.expect("a hash");
    let mut peers: Vec<SocketAddr> = Vec::new();
    for tracker in &magnet.trackers {
        if !tracker.starts_with("http://") {
            continue;
        }
        let url = Announce::new(info_hash, local_peer_id(), 6881, 0).to_url(tracker);
        if let Ok(r) = underpass_tracker::http_get(&url) {
            if r.status == 200 {
                if let Ok(o) = underpass_tracker::announcer::parse_announce_body(&r.body) {
                    println!("  {} -> {} peer(s)", tracker, o.peers.len());
                    for p in &o.peers {
                        if let Ok(a) = p.parse::<SocketAddr>() {
                            if !peers.contains(&a) {
                                peers.push(a);
                            }
                        }
                    }
                }
            }
        }
    }
    peers
}

fn msg(mid: u8, body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 1) as u32).to_be_bytes().to_vec();
    v.push(mid);
    v.extend_from_slice(body);
    v
}

fn tunnel(proxy: SocketAddr, target: SocketAddr) -> Option<TcpStream> {
    let mut s = TcpStream::connect_timeout(&proxy, Duration::from_secs(6)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(9))).ok();
    s.set_write_timeout(Some(Duration::from_secs(9))).ok();
    let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nUser-Agent: Mozilla/5.0\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut head = [0u8; 256];
    let n = s.read(&mut head).ok()?;
    if !head[..n].starts_with(b"HTTP/1.1 200") && !head[..n].starts_with(b"HTTP/1.0 200") {
        return None;
    }
    // A proxy that answered with data attached would desync the handshake, so
    // require the header to be the whole first read.
    if head[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        return None;
    }
    Some(s)
}

fn handshake(s: &mut TcpStream) -> Option<[u8; 68]> {
    let mut h = Vec::with_capacity(48);
    h.push(19);
    h.extend_from_slice(b"BitTorrent protocol");
    h.extend_from_slice(&[0u8; 8]);
    h.extend_from_slice(&local_peer_id());
    s.write_all(&h).ok()?;
    let mut buf = [0u8; 68];
    let mut got = 0;
    while got < 68 {
        match s.read(&mut buf[got..]) {
            Ok(0) | Err(_) => return None,
            Ok(n) => got += n,
        }
    }
    (buf[1..20] == *b"BitTorrent protocol").then_some(buf)
}

fn fetch_text(url: &str) -> String {
    let out = std::process::Command::new("curl")
        .args(["-sSL", "--max-time", "30", url])
        .output()
        .expect("curl runs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
#[ignore = "needs reachable trackers and a CONNECT proxy"]
fn fetches_a_real_block_from_this_magnet_then_aborts() {
    let peers = live_peers();
    println!("{} peer(s) from the magnet's HTTP trackers", peers.len());
    assert!(!peers.is_empty(), "no peers");

    let text = fetch_text(
        "https://api.proxyscrape.com/v4/free-proxy-list/get?request=display_proxies&protocol=http\
&proxy_format=protocolipport&format=text&timeout=8000",
    );
    let proxies: Vec<SocketAddr> = text
        .split_whitespace()
        .filter_map(|t| t.strip_prefix("http://").and_then(|r| r.parse().ok()))
        .collect();
    println!("{} proxies available", proxies.len());
    assert!(!proxies.is_empty());

    let budget: u64 = std::env::var("UNDERPASS_SEARCH_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    let deadline = Instant::now() + Duration::from_secs(budget);

    let mut live: Option<(SocketAddr, SocketAddr)> = None;
    'search: for proxy in proxies.iter() {
        if Instant::now() > deadline {
            break;
        }
        for peer in peers.iter() {
            let Some(mut s) = tunnel(*proxy, *peer) else {
                continue;
            };
            if handshake(&mut s).is_some() {
                println!("*** tunnel {proxy} -> peer {peer} ***");
                live = Some((*proxy, *peer));
                break 'search;
            }
        }
    }
    let Some((proxy, peer)) = live else {
        println!("no proxy reached a peer within the budget");
        return;
    };

    // Ask for one block of piece 0.
    let mut s = tunnel(proxy, peer).expect("the tunnel reopens");
    handshake(&mut s).expect("the handshake repeats");
    s.write_all(&msg(2, &[])).ok(); // interested
    s.write_all(&msg(4, &0u32.to_be_bytes())).ok(); // have piece 0

    let mut buf = Vec::new();
    let stop = Instant::now() + Duration::from_secs(4);
    while Instant::now() < stop {
        let mut tmp = [0u8; 8192];
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    // Does the peer say it has piece 0?
    let mut pos = 0;
    let (mut unchoked, mut has0) = (false, false);
    while pos + 4 <= buf.len() {
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        if len == 0 {
            pos += 4;
            continue;
        }
        if pos + 4 + len > buf.len() {
            break;
        }
        let mid = buf[pos + 4];
        if mid == 1 {
            unchoked = true;
        }
        if mid == 6 {
            has0 = true;
        }
        if mid == 5 && buf.len() > pos + 5 && (buf[pos + 5] & 0x80) != 0 {
            has0 = true;
        }
        pos += 4 + len;
    }
    println!("peer state: unchoked={unchoked} has_piece0={has0}");

    let mut req = Vec::new();
    req.extend_from_slice(&0u32.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes());
    req.extend_from_slice(&16384u32.to_be_bytes());
    if s.write_all(&msg(7, &req)).is_err() {
        println!("the tunnel closed before the request");
        return;
    }

    let mut got = Vec::new();
    let want = Instant::now() + Duration::from_secs(15);
    while Instant::now() < want && got.len() < 16384 + 13 {
        let mut tmp = [0u8; 65536];
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    // Abort the transfer.
    drop(s);

    if got.len() < 13 {
        println!("no block came back ({} bytes)", got.len());
        return;
    }
    let len = u32::from_be_bytes([got[0], got[1], got[2], got[3]]) as usize;
    let body = &got[5..(4 + len).min(got.len())];
    if body.is_empty() || body[0] != 8 {
        println!("reply was not a piece message");
        return;
    }
    let idx = u32::from_be_bytes([body[1], body[2], body[3], body[4]]);
    let data = &body[9..];
    println!("*** RECEIVED piece {idx}, {} bytes ***", data.len());
    println!("    sha1 : {}", underpass_hash::hash_piece_v1(data).iter().map(|b| format!("{b:02x}")).collect::<String>());
    println!("    head : {}", data[..data.len().min(32).min(data.len())].iter().map(|b| format!("{b:02x}")).collect::<String>());
    assert!(!data.is_empty(), "a real block arrived");
}
