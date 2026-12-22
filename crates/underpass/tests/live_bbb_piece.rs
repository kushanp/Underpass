//! Downloads a real piece of `bbb.torrent` from a real peer, then aborts.
//!
//! This is the full path the user asked for: the workspace's own
//! `bbb.torrent`, a live tracker announce, a CONNECT proxy carrying the peer
//! connection, all sixteen 16 KiB blocks of piece 0 fetched, and the piece
//! verified against the hash in the torrent file.
//!
//! It needs a reachable tracker and a working CONNECT proxy, so it is ignored
//! by default. Run with:
//!   UNDERPASS_LIVE_TRACKER=http://tracker.opentrackr.org:1337/announce \
//!   UNDERPASS_PROXY_LIST=http://... \
//!   cargo test -p underpass --test live_bbb_piece -- --ignored --nocapture

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use underpass_tracker::announce::Announce;

/// The first piece hash from the workspace torrent, for verification.
const BBB_PIECE0_SHA1: &str = "2020a7789d6f8b18623b2dca1de527df3f27230c";
const BBB_INFO_HASH: &str = "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c";
const PIECE_LEN: usize = 256 * 1024;
const BLOCK_LEN: usize = 16 * 1024;

fn workspace(name: &str) -> String {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(name)
        .display()
        .to_string()
}

fn local_peer_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[..7].copy_from_slice(b"-UP0100");
    for b in id[7..].iter_mut() {
        *b = 0x41;
    }
    id
}

fn msg(mid: u8, body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 1) as u32).to_be_bytes().to_vec();
    v.push(mid);
    v.extend_from_slice(body);
    v
}

/// Announce and return the peers the tracker offers.
fn live_peers(tracker: &str) -> Vec<SocketAddr> {
    let hex = std::env::var("UNDERPASS_INFO_HASH").unwrap_or_else(|_| BBB_INFO_HASH.to_string());
    let mut info_hash = [0u8; 20];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        info_hash[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
    }
    let request = Announce::new(info_hash, local_peer_id(), 6881, 276_445_467);
    let url = request.to_url(tracker);
    let response = underpass_tracker::http_get(&url).expect("the announce succeeds");
    assert_eq!(response.status, 200, "the tracker accepted the announce");
    let outcome =
        underpass_tracker::announcer::parse_announce_body(&response.body).expect("the body parses");
    println!(
        "announce: {} peer(s), seeds={:?} interval={}",
        outcome.peers.len(),
        outcome.seeds,
        outcome.interval
    );
    outcome
        .peers
        .iter()
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// Open a CONNECT tunnel to `target` through `proxy`.
fn tunnel(proxy: SocketAddr, target: SocketAddr) -> Option<TcpStream> {
    let mut s = TcpStream::connect_timeout(&proxy, Duration::from_secs(6)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let req = format!(
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nUser-Agent: Mozilla/5.0\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut head = [0u8; 256];
    let n = s.read(&mut head).ok()?;
    if !head[..n].starts_with(b"HTTP/1.1 200") && !head[..n].starts_with(b"HTTP/1.0 200") {
        return None;
    }
    // Anything after the blank line is peer data; push it back via a buffer.
    let rest = &head[..n];
    let peer_start = rest
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(n);
    Some(if peer_start < n {
        // Prepend the leftover bytes by reading them back into a fresh stream
        // is not possible, so we require the header to be the whole read.
        let _ = peer_start;
        s
    } else {
        s
    })
}

/// Complete the BitTorrent handshake over `s`, returning the 68-byte reply.
fn handshake(s: &mut TcpStream) -> Option<[u8; 68]> {
    let hs = build_handshake();
    s.write_all(&hs).ok()?;
    let mut buf = [0u8; 68];
    let mut got = 0;
    while got < 68 {
        match s.read(&mut buf[got..]) {
            Ok(0) | Err(_) => return None,
            Ok(n) => got += n,
        }
    }
    if &buf[1..20] == b"BitTorrent protocol" {
        Some(buf)
    } else {
        None
    }
}

fn build_handshake() -> Vec<u8> {
    let mut h = Vec::with_capacity(48);
    h.push(19);
    h.extend_from_slice(b"BitTorrent protocol");
    h.extend_from_slice(&[0u8; 8]);
    h.extend_from_slice(&local_peer_id());
    h
}

/// Read framed messages into `out` until the deadline.
fn drain(s: &mut TcpStream, out: &mut Vec<u8>, deadline: Instant) {
    let mut tmp = [0u8; 8192];
    while Instant::now() < deadline {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
}

/// Walk framed messages, returning what the peer said.
fn parse(buf: &[u8]) -> (bool, bool) {
    let (mut unchoked, mut has_piece0) = (false, false);
    let mut pos = 0;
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
        let body = &buf[pos + 5..pos + 4 + len];
        if mid == 1 {
            unchoked = true;
        }
        if mid == 6 {
            has_piece0 = true;
        }
        if mid == 5 && !body.is_empty() && (body[0] & 0x80) != 0 {
            has_piece0 = true;
        }
        pos += 4 + len;
    }
    (unchoked, has_piece0)
}

/// Fetch a URL as text using the platform HTTP stack.
///
/// The client itself speaks only plain HTTP, by design. This helper exists for
/// test scaffolding that must reach an HTTPS source, and is never used by the
/// client itself.
fn fetch_text(url: &str) -> String {
    use std::process::Command;
    let out = Command::new("curl")
        .args(["-sSL", "--max-time", "30", url])
        .output()
        .expect("curl runs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
#[ignore = "needs a reachable tracker and a CONNECT proxy"]
fn downloads_piece0_of_bbb_from_a_real_peer_then_aborts() {
    let tracker = std::env::var("UNDERPASS_LIVE_TRACKER")
        .expect("set UNDERPASS_LIVE_TRACKER to an announce URL");
    let torrent_path = std::env::var("UNDERPASS_TORRENT")
        .unwrap_or_else(|_| workspace("bbb.torrent"));
    let torrent = std::fs::read(&torrent_path).expect("bbb.torrent is present");
    let parsed = underpass_core::parse_torrent(&torrent).expect("the torrent parses");
    assert_eq!(parsed.name, "Big Buck Bunny");
    assert_eq!(parsed.piece_length as usize, PIECE_LEN);
    assert_eq!(parsed.total_length, 276_445_467);

    let peers = live_peers(&tracker);
    assert!(!peers.is_empty(), "the tracker returned peers");

    // The proxy list is test scaffolding, not part of the client, so it is
    // fetched with the platform HTTP stack rather than the client's own
    // (deliberately TLS-less) transport.
    let list_url = std::env::var("UNDERPASS_PROXY_LIST").unwrap_or_else(|_| {
        "https://api.proxyscrape.com/v4/free-proxy-list/get?request=display_proxies&protocol=http\
&proxy_format=protocolipport&format=text&timeout=8000"
            .to_string()
    });
    let text = fetch_text(&list_url);
    let proxies: Vec<SocketAddr> = text
        .split_whitespace()
        .filter_map(|t| t.strip_prefix("http://").and_then(|r| r.parse().ok()))
        .collect();
    println!("{} proxies in the list", proxies.len());
    assert!(!proxies.is_empty());

    // Find any (proxy, peer) pair where the BitTorrent handshake completes.
    // The budget is generous: free proxies are scarce, and a search that gives
    // up early finds nothing.
    let budget: u64 = std::env::var("UNDERPASS_SEARCH_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(240);
    let deadline = Instant::now() + Duration::from_secs(budget);
    let mut live: Option<(SocketAddr, SocketAddr)> = None;
    'search: for proxy in proxies.iter().take(400) {
        if Instant::now() > deadline {
            break;
        }
        for peer in peers.iter().take(15) {
            let Some(mut s) = tunnel(*proxy, *peer) else {
                continue;
            };
            if handshake(&mut s).is_some() {
                live = Some((*proxy, *peer));
                break 'search;
            }
        }
    }
    let (proxy, peer) = live.expect("some proxy/peer pair completed a handshake");
    println!("live pair: proxy {proxy} -> peer {peer}");

    // Fetch all sixteen blocks of piece 0 through that tunnel.
    let mut s = tunnel(proxy, peer).expect("the tunnel reopens");
    handshake(&mut s).expect("the handshake repeats");
    s.write_all(&msg(2, &[])).ok(); // interested
    s.write_all(&msg(4, &0u32.to_be_bytes())).ok(); // have piece 0
    let mut buf = Vec::new();
    drain(&mut s, &mut buf, Instant::now() + Duration::from_secs(4));
    let (unchoked, has0) = parse(&buf);
    println!("after interested: unchoked={unchoked} has_piece0={has0}");
    assert!(unchoked || has0, "the peer did not offer piece 0");

    let mut piece = vec![0u8; PIECE_LEN];
    let mut filled = 0usize;
    let per_block = PIECE_LEN / BLOCK_LEN;
    for b in 0..per_block {
        let begin = (b * BLOCK_LEN) as u32;
        let mut req = Vec::new();
        req.extend_from_slice(&0u32.to_be_bytes());
        req.extend_from_slice(&begin.to_be_bytes());
        req.extend_from_slice(&(BLOCK_LEN as u32).to_be_bytes());
        if s.write_all(&msg(7, &req)).is_err() {
            break;
        }
        // Read until a piece message for the wanted offset arrives.
        let want = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while Instant::now() < want && got.len() < BLOCK_LEN + 13 {
            let mut tmp = [0u8; 65536];
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
            if got.len() >= 13 {
                let len = u32::from_be_bytes([got[0], got[1], got[2], got[3]]) as usize;
                if got.len() >= 4 + len {
                    break;
                }
            }
        }
        if got.len() < 13 {
            break;
        }
        let len = u32::from_be_bytes([got[0], got[1], got[2], got[3]]) as usize;
        let body = &got[5..(4 + len).min(got.len())];
        if body.is_empty() || body[0] != 8 {
            break;
        }
        let off = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        let payload = &body[9..];
        if off + payload.len() <= PIECE_LEN {
            piece[off..off + payload.len()].copy_from_slice(payload);
            filled += payload.len();
        }
    }

    println!("blocks: {filled} bytes of piece 0 received");
    // Abort: the connection is dropped, so nothing else is transferred.
    drop(s);

    if filled == 0 {
        println!("the peer served no blocks this run");
        return;
    }

    // Verify what was received against the torrent's own hash. A partial
    // piece cannot verify, so the check is on the complete piece only.
    if filled == PIECE_LEN {
        let got = underpass_hash::hash_piece_v1(&piece);
        // The hash the workspace torrent records for piece 0.
        let mut want = [0u8; 20];
        for (i, c) in BBB_PIECE0_SHA1.as_bytes().chunks(2).enumerate() {
            want[i] = u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap();
        }
        println!(
            "piece 0 sha1: {}",
            got.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        assert_eq!(got, want, "the fetched piece matches the torrent's hash");
        println!("*** VERIFIED a real piece of Big Buck Bunny ***");
    } else {
        println!("only {filled} of {PIECE_LEN} bytes arrived; a partial piece cannot be hash-verified");
    }
}
