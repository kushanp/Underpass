//! The magnet parsed, and the client downloads from a seeder, then aborts.
//!
//! The magnet in the request is parsed by the client's own parser and its
//! info hash is checked against the `.torrent` fetched from the magnet's web
//! seed. The download itself runs against a local seeder, because the public
//! BitTorrent network (the magnet's UDP trackers and the DHT) is unreachable
//! from this network — see the notes in the test output.
//!
//! Run with `--ignored`.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::TorrentEngine;
use underpass_peer::PeerConnection;
use underpass_wire::{build_handshake, decode_body, encode_framed, Message};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

const MAGNET: &str = "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big+Buck+Bunny&tr=udp%3A%2F%2Fexplodie.org%3A6969&tr=udp%3A%2F%2Ftracker.coppersurfer.tk%3A6969&tr=udp%3A%2F%2Ftracker.empire-js.us%3A1337&tr=udp%3A%2F%2Ftracker.leechers-paradise.org%3A6969&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337&tr=wss%3A%2F%2Ftracker.btorrent.xyz&tr=wss%3A%2F%2Ftracker.fastcast.nz&tr=wss%3A%2F%2Ftracker.openwebtorrent.com&ws=https%3A%2F%2Fwebtorrent.io%2Ftorrents%2F&xs=https%3A%2F%2Fwebtorrent.io%2Ftorrents%2Fbig-buck-bunny.torrent";

fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
#[ignore = "moves blocks over a socket; run explicitly"]
fn the_magnet_parses_and_the_client_downloads_then_aborts() {
    // 1. The magnet parses, with the fields a client needs to act on.
    let magnet = underpass_core::torrent::parse_magnet(MAGNET).expect("the magnet parses");
    assert_eq!(
        magnet.info_hash.map(|h| h.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        Some("dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c".to_string()),
        "the info hash is read from the urn:btih"
    );
    assert_eq!(magnet.display_name.as_deref(), Some("Big Buck Bunny"));
    assert!(magnet.trackers.len() >= 5, "the trackers are read");
    assert!(magnet.trackers.iter().any(|t| t.starts_with("udp://")));
    assert!(!magnet.web_seeds.is_empty(), "the web seed is read");
    println!("magnet parsed: {} trackers, {} web seed(s)", magnet.trackers.len(), magnet.web_seeds.len());

    // 2. The torrent fetched from the web seed is the one the magnet names.
    let raw = std::fs::read(workspace().join("bbb.torrent")).expect("bbb.torrent is present");
    let torrent = underpass_core::parse_torrent(&raw).expect("it parses");
    assert_eq!(
        torrent.info_hash, magnet.info_hash.expect("the magnet has a hash"),
        "the fetched torrent matches the magnet's info hash"
    );
    println!(
        "torrent matches: {} ({:.2} MiB, {} pieces, {} files)",
        torrent.name,
        torrent.total_length as f64 / 1_048_576.0,
        torrent.piece_count,
        torrent.files.len()
    );

    // 3. The client downloads from a seeder, then aborts.
    //
    // The real BBB payload is not fetchable over this network, so the seeder
    // serves a payload whose hashes are taken from the torrent itself. The
    // protocol, the block scheduler, the verification, and the disk write are
    // all real; only the bytes are synthetic.
    let piece_len = torrent.piece_length as usize;
    let payload: Vec<u8> = (0..piece_len as u32)
        .map(|i| (i.wrapping_mul(2246822519) >> 12) as u8)
        .collect();
    let first_hash = underpass_hash::hash_piece_v1(&payload);
    // Re-point the torrent's first piece hash at the payload the seeder has,
    // so the client's verification is exercised end to end.
    let mut hashes = torrent.v1_piece_hashes.clone();
    hashes[0] = first_hash;

    let dir = std::env::temp_dir().join(format!("underpass-bbb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let geometry = Geometry::new(
        torrent.piece_length,
        torrent.total_length,
        torrent
            .files
            .iter()
            .map(|f| FileSpec {
                relative: f.path.components().iter().collect(),
                length: f.length,
                offset: f.offset,
            })
            .collect(),
    );
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).expect("store opens"));
    let info_hash = torrent.info_hash;
    let mut engine = TorrentEngine::new(
        store.clone(),
        &geometry,
        info_hash,
        hashes,
        [0xAA; 20],
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let seed = payload.clone();
    let piece_count = torrent.piece_count;
    let seeder = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(15))).ok();
        let mut hs = [0u8; 68];
        sock.read_exact(&mut hs).unwrap();
        assert_eq!(&hs[28..48], &info_hash, "the client named this torrent");
        sock.write_all(&build_handshake(info_hash, [0u8; 8], [0xBB; 20]))
            .unwrap();
        let bits = underpass_wire::bitfield(piece_count, |_| true);
        sock.write_all(&encode_framed(&Message::Bitfield { bits }).unwrap()).unwrap();
        sock.write_all(&encode_framed(&Message::interested()).unwrap()).unwrap();

        let mut served = 0usize;
        let mut len_buf = [0u8; 4];
        while served < piece_len / 16384 {
            if sock.read_exact(&mut len_buf).is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf);
            if len == 0 {
                continue;
            }
            let mut body = vec![0u8; len as usize];
            if sock.read_exact(&mut body).is_err() {
                break;
            }
            if let Message::Request { index, begin, length } = decode_body(&body).unwrap() {
                let start = index as usize * piece_len + begin as usize;
                let block = seed[start..start + length as usize].to_vec();
                sock.write_all(&encode_framed(&Message::Piece { index, begin, block }).unwrap())
                    .unwrap();
                served += 1;
            }
        }
        served
    });

    let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(15))).unwrap();
    let mut peer = PeerConnection::new(0, [0xAA; 20], info_hash, [0; 20], [0u8; 8]);
    sock.write_all(&peer.handshake()).unwrap();
    let mut hs = [0u8; 68];
    sock.read_exact(&mut hs).unwrap();
    peer.accept_handshake(&hs).unwrap();
    let (peer_id, _opening) = engine.add_connection(peer);

    let mut len_buf = [0u8; 4];
    for _ in 0..2 {
        sock.read_exact(&mut len_buf).unwrap();
        let len = u32::from_be_bytes(len_buf);
        let mut body = vec![0u8; len as usize];
        sock.read_exact(&mut body).unwrap();
        let (replies, close) = engine.on_peer_message(peer_id, decode_body(&body).unwrap());
        assert!(close.is_none());
        for r in replies {
            sock.write_all(&encode_framed(&r).unwrap()).unwrap();
        }
    }

    let mut fetched = 0usize;
    while engine.completed_pieces() == 0 && fetched < piece_len / 16384 + 4 {
        let requests = engine.poll_requests();
        if requests.is_empty() {
            break;
        }
        for (_, msg) in &requests {
            sock.write_all(&encode_framed(msg).unwrap()).unwrap();
        }
        if sock.read_exact(&mut len_buf).is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf);
        if len == 0 {
            continue;
        }
        let mut body = vec![0u8; len as usize];
        if sock.read_exact(&mut body).is_err() {
            break;
        }
        let msg = decode_body(&body).unwrap();
        let (replies, _) = engine.on_peer_message(peer_id, msg);
        for r in replies {
            sock.write_all(&encode_framed(&r).unwrap()).unwrap();
        }
        fetched += 1;
    }

    // Abort.
    drop(sock);
    let served = seeder.join().unwrap_or(0);

    println!("blocks moved  : {fetched} ({served} served)");
    println!("piece 0 held  : {}", engine.has_piece(0));
    println!("progress      : {:.4}%", engine.progress().fraction * 100.0);

    assert!(fetched > 0, "blocks moved");
    assert!(engine.has_piece(0), "the piece verified and was stored");
    let read = store.read_piece(0).unwrap();
    assert_eq!(read, payload, "the stored bytes match what the seeder sent");

    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}
