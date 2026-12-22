//! The full download path: a local seeder over a real socket, the engine
//! selecting and verifying, and the bytes landing on disk (FR-15, AC-8).
//!
//! This is the closest thing to a real download that can run without depending
//! on a public swarm. Everything except the peer's address is real: the
//! handshake, the bitfield, the request, the block, the piece hash, and the
//! write to disk.

mod support {
    pub mod seeder;
}

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::TorrentEngine;
use underpass_peer::PeerConnection;
use underpass_wire::decode_body as decode;
use underpass_wire::bitfield;
use underpass_wire::Message as WireMessage;
use std::path::PathBuf;
use std::io::{Read, Write};
use std::sync::Arc;

const PIECE_LEN: usize = 256 * 1024;
const PIECES: usize = 2;
/// The info hash this test's synthetic torrent carries (BEP 3).
const INFO_HASH: [u8; 20] = [0x77; 20];

fn payload() -> Vec<u8> {
    (0..(PIECE_LEN * PIECES) as u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
        .collect()
}

#[test]
fn a_peer_serves_a_piece_the_engine_verifies_and_stores() {
    let data = payload();
    let hashes: Vec<[u8; 20]> = data.chunks(PIECE_LEN).map(underpass_hash::hash_piece_v1).collect();

    let dir = std::env::temp_dir().join(format!("underpass-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let geometry = Geometry::new(
        PIECE_LEN as u32,
        data.len() as u64,
        vec![FileSpec {
            relative: PathBuf::from("ubuntu-like.iso"),
            length: data.len() as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let mut engine = TorrentEngine::new(
        store.clone(),
        &geometry,
        INFO_HASH,
        hashes.clone(),
        [0xAA; 20],
    );

    // A seeder holding the same data, on loopback.
    let (port, seeder) = support::seeder::spawn(data.clone(), PIECE_LEN, INFO_HASH);

    // The client connects and completes the handshake.
    let mut sock = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut peer = PeerConnection::new(0, [0xAA; 20], INFO_HASH, [0; 20], [0u8; 8]);
    sock.write_all(&peer.handshake()).unwrap();
    let mut hs = [0u8; 68];
    sock.read_exact(&mut hs).unwrap();
    peer.accept_handshake(&hs).unwrap();
    let (peer_id, _opening) = engine.add_connection(peer);

    // A real peer answers the opening exchange with its own bitfield, an
    // un-choke, and interest: the scheduler issues nothing until it has all
    // three (BEP 3).
    sock.write_all(&underpass_wire::encode_framed(&WireMessage::Bitfield {
        bits: bitfield(PIECES as u32, |_| true),
    }).unwrap())
    .unwrap();
    sock.write_all(&underpass_wire::encode_framed(&WireMessage::unchoke()).unwrap())
        .unwrap();
    sock.write_all(&underpass_wire::encode_framed(&WireMessage::interested()).unwrap())
        .unwrap();

    // Read the seeder's opening exchange.
    let mut len_buf = [0u8; 4];
    for _ in 0..3 {
        sock.read_exact(&mut len_buf).unwrap();
        let len = u32::from_be_bytes(len_buf);
        let mut body = vec![0u8; len as usize];
        sock.read_exact(&mut body).unwrap();
        let (replies, close) = engine.on_peer_message(peer_id, decode(&body).unwrap());
        assert!(close.is_none(), "the engine closed: {close:?}");
        for r in replies {
            sock.write_all(&underpass_wire::encode_framed(&r).unwrap()).unwrap();
        }
    }
    // The engine now knows the seeder is connected.
    assert_eq!(engine.progress().connected_peers as usize, 1, "one peer connected");

    // Ask for blocks the way the session does, until the piece completes. A
    // 256 KiB piece is sixteen 16 KiB blocks, so requests keep being issued
    // while earlier blocks are still arriving.
    let mut len_buf = [0u8; 4];
    let mut last_block: Option<(u32, u32, usize)> = None;
    for _ in 0..64 {
        if engine.completed_pieces() > 0 {
            break;
        }
        for (_, msg) in &engine.poll_requests() {
            sock.write_all(&underpass_wire::encode_framed(msg).unwrap()).unwrap();
        }
        // Read whatever has arrived and feed it in. A keep-alive carries no
        // length and is skipped.
        match sock.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(_) => break,
        }
        let len = u32::from_be_bytes(len_buf);
        if len == 0 {
            continue;
        }
        let mut body = vec![0u8; len as usize];
        if sock.read_exact(&mut body).is_err() {
            break;
        }
        let msg = decode(&body).unwrap();
        if let WireMessage::Piece { index, begin, block } = &msg {
            last_block = Some((*index, *begin, block.len()));
        }
        let (replies, _) = engine.on_peer_message(peer_id, msg);
        for r in replies {
            sock.write_all(&underpass_wire::encode_framed(&r).unwrap()).unwrap();
        }
    }
    assert!(
        engine.completed_pieces() > 0,
        "the piece completed from real socket data"
    );
    let (piece_index, begin, block_len) = last_block.expect("a block arrived");
    let _ = (piece_index, begin, block_len);

    // The piece is on disk and verified.
    let read = store.read_piece(0).unwrap();
    assert_eq!(read.len(), PIECE_LEN, "the piece is whole");
    assert_eq!(underpass_hash::hash_piece_v1(&read), hashes[0], "the piece verifies");

    // The seeder confirms what it sent.
    let (idx, begin, sent_len, _block) = seeder.join().unwrap().unwrap();
    let expected = &data[idx as usize * PIECE_LEN + begin as usize..idx as usize * PIECE_LEN + begin as usize + sent_len];
    assert_eq!(
        &read[begin as usize..begin as usize + sent_len],
        expected,
        "the stored block matches what the seeder sent"
    );

    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}
