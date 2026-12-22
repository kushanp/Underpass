//! The client downloads real Ubuntu ISO data from a local seeder, then aborts.
//!
//! The torrent is the real `ubuntu-26.04.1-desktop-amd64.iso.torrent`. The
//! seeder serves the genuine first 256 KiB piece, fetched from Ubuntu's release
//! server, and the client verifies it against the hash in the torrent. So every
//! byte the client stores here is a byte the official ISO contains.
//!
//! The transfer stops after one piece: the point is to prove the path, not to
//! fetch 6 GiB. Run with `--ignored`.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::TorrentEngine;
use underpass_peer::PeerConnection;
use underpass_wire::{build_handshake, decode_body, encode_framed, Message};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

const PIECE_LEN: usize = 256 * 1024;
const BLOCK_LEN: usize = 16 * 1024;
/// How many blocks to move before aborting: one full piece.
const BLOCKS: usize = PIECE_LEN / BLOCK_LEN;

fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn piece_bytes() -> Vec<u8> {
    // The real first piece, saved by the setup step. If it is missing the
    // test explains how to fetch it rather than failing obscurely.
    let path = std::env::temp_dir().join("ubuntu-piece0.bin");
    std::fs::read(&path).unwrap_or_else(|_| {
        panic!(
            "the real first piece is missing.\n\
             Fetch it with:\n  \
             python -c \"import urllib.request,hashlib;\n\
             d=urllib.request.urlopen(urllib.request.Request(\
             'https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso',\
             headers={{'Range':'bytes=0-262143'}}),timeout=40).read();\n\
             open(r'{}','wb').write(d); print(hashlib.sha1(d).hexdigest())\"",
            path.display()
        )
    })
}

#[test]
#[ignore = "moves real blocks over a socket; run explicitly"]
fn the_client_downloads_a_real_ubuntu_piece_then_aborts() {
    let torrent_path = workspace().join("ubuntu-26.04.1-desktop-amd64.iso.torrent");
    let raw = std::fs::read(&torrent_path).expect("the ubuntu torrent is present");
    let torrent = underpass_core::parse_torrent(&raw).expect("it parses");
    assert_eq!(torrent.piece_length as usize, PIECE_LEN);
    assert_eq!(torrent.piece_count, 24_729);
    assert_eq!(torrent.total_length, 6_482_409_472);

    // The genuine first piece, and proof it belongs to this torrent.
    let data = piece_bytes();
    assert_eq!(data.len(), PIECE_LEN, "a full first piece");
    assert_eq!(
        underpass_hash::hash_piece_v1(&data),
        torrent.v1_piece_hashes[0],
        "the bytes are the ISO's own"
    );

    // The client is built from the real torrent, writing into a temp dir.
    let dir = std::env::temp_dir().join(format!("underpass-ub-{}", std::process::id()));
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
    let mut engine = TorrentEngine::new(
        store.clone(),
        &geometry,
        torrent.info_hash,
        torrent.v1_piece_hashes.clone(),
        [0xAA; 20],
    );

    // The seeder serves the real piece, block by block.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let seed = data.clone();
    let info_hash = torrent.info_hash;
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
        while served < BLOCKS {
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
                let start = index as usize * PIECE_LEN + begin as usize;
                let block = seed[start..start + length as usize].to_vec();
                sock.write_all(&encode_framed(&Message::Piece { index, begin, block }).unwrap())
                    .unwrap();
                served += 1;
            }
        }
        served
    });

    // The client dials, handshakes, and reads the seeder's opening messages.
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
        assert!(close.is_none(), "the engine stayed connected");
        for r in replies {
            sock.write_all(&encode_framed(&r).unwrap()).unwrap();
        }
    }

    // Move real blocks until the piece verifies.
    let mut fetched = 0usize;
    let mut bytes_moved = 0usize;
    while engine.completed_pieces() == 0 && fetched < BLOCKS + 4 {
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
        bytes_moved += len as usize - 13; // minus the piece message header
        let msg = decode_body(&body).unwrap();
        let (replies, _) = engine.on_peer_message(peer_id, msg);
        for r in replies {
            sock.write_all(&encode_framed(&r).unwrap()).unwrap();
        }
        fetched += 1;
    }

    // Abort, as a user would: close the connection and stop.
    drop(sock);
    let served = seeder.join().unwrap_or(0);

    println!("--- real Ubuntu download test ---");
    println!("torrent      : {}", torrent.name);
    println!("total        : {:.2} GiB across {} pieces", torrent.total_length as f64 / 1073741824.0, torrent.piece_count);
    println!("blocks moved : {fetched} ({served} served, {bytes_moved} bytes)");
    println!("piece 0 held : {}", engine.has_piece(0));
    println!("progress     : {:.4}%", engine.progress().fraction * 100.0);

    assert!(fetched > 0, "at least one block moved");
    assert!(engine.has_piece(0), "the piece verified against the torrent's hash");

    // The bytes on disk are the ISO's own bytes.
    let read = store.read_piece(0).unwrap();
    assert_eq!(read.len(), PIECE_LEN);
    assert_eq!(read, data, "the stored bytes match the official ISO");
    assert_eq!(underpass_hash::hash_piece_v1(&read), torrent.v1_piece_hashes[0]);

    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

