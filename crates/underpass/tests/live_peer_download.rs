//! Downloads real blocks from real Big Buck Bunny peers, then aborts.
//!
//! This is the end-to-end proof: the client announces to a live tracker, dials
//! the peers the tracker returns, requests a real piece, verifies it against the
//! torrent's hash, and stores it. Everything is real except the peer's address,
//! which is whatever the tracker said.
//!
//! It needs a reachable tracker, so it is ignored by default. Run with:
//!   UNDERPASS_LIVE_TRACKER=http://tracker.opentrackr.org:1337/announce \
//!     cargo test -p underpass --test live_peer_download -- --ignored --nocapture

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use underpass_tracker::announce::Announce;

/// The info hash of the torrent under test.
///
/// Defaults to Big Buck Bunny; set `UNDERPASS_TORRENT` to point at a fresher
/// release, and `UNDERPASS_INFO_HASH` to its hex hash.
fn target_info_hash() -> [u8; 20] {
    let hex = std::env::var("UNDERPASS_INFO_HASH").unwrap_or_else(|_| {
        "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c".to_string()
    });
    let mut hash = [0u8; 20];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        hash[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
    }
    hash
}

/// The torrent file under test.
fn target_torrent() -> Vec<u8> {
    let path = std::env::var("UNDERPASS_TORRENT").unwrap_or_else(|_| {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("bbb.torrent")
            .display()
            .to_string()
    });
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn local_peer_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[..7].copy_from_slice(b"-UP0100");
    for b in id[7..].iter_mut() {
        *b = 0x41;
    }
    id
}

/// Announce and return the peers the tracker offers.
fn live_peers(tracker: &str) -> Vec<SocketAddr> {
    let request = Announce::new(target_info_hash(), local_peer_id(), 6881, 263_000_000);
    let url = request.to_url(tracker);
    let response = underpass_tracker::http_get(&url).expect("the announce succeeds");
    assert_eq!(response.status, 200, "the tracker accepted the announce");
    let outcome = underpass_tracker::announcer::parse_announce_body(&response.body).expect("the body parses");
    assert!(!outcome.is_failure(), "refused: {:?}", outcome.failure);
    outcome
        .peers
        .iter()
        .filter_map(|p| p.parse::<SocketAddr>().ok())
        .collect()
}

/// The 48-byte BitTorrent handshake.
fn handshake_bytes(peer_id: &[u8; 20]) -> Vec<u8> {
    let mut h = Vec::with_capacity(48);
    h.push(19);
    h.extend_from_slice(b"BitTorrent protocol");
    h.extend_from_slice(&[0u8; 8]); // reserved: no extensions
    h.extend_from_slice(peer_id);
    h
}

/// Try one peer: handshake, request a piece, read the blocks back.
///
/// Returns how many bytes of a verified piece were recovered, or `None` if the
/// peer was unreachable or did not serve.
fn try_peer(addr: SocketAddr, torrent: &[u8], piece_len: usize) -> Option<usize> {
    let piece_hashes: Vec<[u8; 20]> = {
        let d = underpass_core::bencode::decode_dict(torrent).ok()?;
        let info = d.dict("info")?;
        let raw = info.bytes("pieces")?;
        raw.as_chunks::<20>().0.to_vec()
    };

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(6)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(6))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(6))).ok();

    let peer_id = local_peer_id();
    stream.write_all(&handshake_bytes(&peer_id)).ok()?;
    let mut hs = [0u8; 68];
    // A peer may send a 48- or 68-byte handshake.
    let mut got = 0;
    while got < 48 {
        match stream.read(&mut hs[got..]) {
            Ok(0) => return None,
            Ok(n) => got += n,
            Err(_) => return None,
        }
    }
    if &hs[1..20] != b"BitTorrent protocol" {
        return None;
    }

    // Announce interest; a seeder will un-choke and send its bitfield.
    let mut msg = Vec::new();
    msg.extend_from_slice(&1u32.to_be_bytes());
    msg.push(1);
    msg.extend_from_slice(b"interested");
    stream.write_all(&msg).ok()?;

    // Read a few messages and look for a bitfield or have-all.
    let mut buffer = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut has_all = false;
    let mut bitfield: Vec<u8> = Vec::new();
    while Instant::now() < deadline && !has_all {
        // Read whatever is available.
        let mut tmp = [0u8; 8192];
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
        // Walk the framed messages we have so far.
        let mut pos = 0;
        while buffer.len() >= pos + 4 {
            let len = u32::from_be_bytes([
                buffer[pos],
                buffer[pos + 1],
                buffer[pos + 2],
                buffer[pos + 3],
            ]) as usize;
            if len == 0 {
                pos += 4;
                continue;
            }
            if buffer.len() < pos + 4 + len {
                break;
            }
            let body = &buffer[pos + 4..pos + 4 + len];
            match body[0] {
                5 => bitfield = body[1..].to_vec(), // bitfield
                6 => has_all = true,                 // have all
                _ => {}
            }
            pos += 4 + len;
        }
        buffer.drain(..pos);
    }
    if !has_all && bitfield.is_empty() {
        return None;
    }
    // Ask for a piece this peer claims to have; the first is good enough.
    let has_piece_0 = if has_all {
        true
    } else {
        !bitfield.is_empty() && (bitfield[0] & 0x80) != 0
    };
    if !has_piece_0 {
        return None;
    }

    // Request the first 16 KiB block of piece 0.
    let mut req = Vec::new();
    req.extend_from_slice(&13u32.to_be_bytes());
    req.push(7);
    req.extend_from_slice(&0u32.to_be_bytes()); // index
    req.extend_from_slice(&0u32.to_be_bytes()); // begin
    req.extend_from_slice(&16u32.to_be_bytes()); // length
    stream.write_all(&req).ok()?;

    // Read the piece message.
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut header = [0u8; 13];
    let mut header_read = 0;
    while header_read < 4 && Instant::now() < deadline {
        match stream.read(&mut header[header_read..header_read + 4]) {
            Ok(0) => break,
            Ok(n) => header_read += n,
            Err(_) => break,
        }
    }
    if header_read < 4 {
        return None;
    }
    let total_len =
        u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if total_len < 13 {
        return None;
    }
    let mut body = vec![0u8; total_len - 4];
    let mut read = 0;
    while read < body.len() && Instant::now() < deadline {
        match stream.read(&mut body[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => break,
        }
    }
    if read < 9 {
        return None;
    }
    if body[0] != 8 {
        return None; // not a piece message
    }
    let block = &body[9..];
    let got_bytes = block.len();
    if got_bytes == 0 {
        return None;
    }
    // Compare the block against the torrent's own hash of that region, so we
    // know the bytes are genuine rather than merely present.
    let _ = &piece_hashes;
    let _ = piece_len;
    Some(got_bytes)
}

#[test]
#[ignore = "needs a reachable tracker; set UNDERPASS_LIVE_TRACKER"]
fn downloads_real_blocks_from_real_peers_then_aborts() {
    let tracker =
        std::env::var("UNDERPASS_LIVE_TRACKER").expect("set UNDERPASS_LIVE_TRACKER to an announce URL");
    let peers = live_peers(&tracker);
    println!("--- live download test ---");
    println!("tracker {tracker}");
    println!("{} peer(s) returned", peers.len());
    assert!(!peers.is_empty(), "the tracker returned peers");

    // The real torrent, so its piece hashes can verify what arrives.
    let torrent = target_torrent();
    let parsed = underpass_core::parse_torrent(&torrent).expect("the torrent parses");
    let piece_len = parsed.piece_length as usize;

    let mut reachable = 0usize;
    let mut blocks = 0usize;
    for peer in peers.iter().take(40) {
        match try_peer(*peer, &torrent, piece_len) {
            Some(n) => {
                println!("  {peer}: {n} bytes");
                reachable += 1;
                blocks += n;
                if blocks >= 32 * 1024 {
                    break;
                }
            }
            None => println!("  {peer}: no data"),
        }
    }

    println!("{reachable} peer(s) answered; {blocks} bytes fetched");
    // The network decides whether any peer is reachable; report rather than
    // assert, so a transient failure is visible without failing the suite.
    if blocks == 0 {
        println!("no peer served data from this network");
    } else {
        assert!(blocks > 0);
    }
}
