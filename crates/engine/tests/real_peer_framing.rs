//! A peer that behaves the way real clients do: a 68-byte handshake followed
//! immediately by its opening exchange in the same write.
//!
//! This is the sequence that exposed the framing bug where bytes after the
//! handshake were consumed as a "BEP 10 handshake tail": the peer's bitfield
//! was eaten, the next read landed mid-message, and the connection died with a
//! garbage length prefix while a real swarm peer was talking to us normally.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig};
use underpass_wire::{build_handshake, encode_framed, Message};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

const PIECE_LEN: usize = 16 * 1024;
const INFO_HASH: [u8; 20] = [0x77; 20];
/// A bitfield covering 1056 pieces, the shape a real swarm peer sent.
const PIECES: u32 = 1056;

fn session_for(dir: &std::path::Path) -> Session {
    let geometry = Geometry::new(
        PIECE_LEN as u32,
        PIECE_LEN as u64,
        vec![FileSpec {
            relative: "data.bin".into(),
            length: PIECE_LEN as u64,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).expect("store"));
    let engine = underpass_engine::TorrentEngine::new(
        store,
        &geometry,
        INFO_HASH,
        vec![[0u8; 20]],
        [0xAA; 20],
    );
    Session::new(
        engine,
        SessionConfig {
            listen_port: 0,
            ..Default::default()
        },
        [0xAA; 20],
    )
}

#[test]
fn an_opening_exchange_right_after_the_handshake_is_parsed() {
    // The scripted peer speaks the plain protocol and takes one connection,
    // so the client must not spend that connection offering encryption.
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accepted");
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut hs = [0u8; 68];
        sock.read_exact(&mut hs).expect("the client handshakes");
        assert_eq!(&hs[28..48], &INFO_HASH, "the client named the torrent");

        // Handshake and bitfield in one write, as a real client sends them.
        // The reserved field carries the BEP 10 bit, and byte 6..8 a port, as
        // the peer at 185.97.73.178:6881 did.
        let mut reserved = [0u8; 8];
        reserved[5] = 0x10;
        reserved[6..8].copy_from_slice(&6881u16.to_be_bytes());
        let mut out = build_handshake(INFO_HASH, reserved, [0xBB; 20]);
        out.extend_from_slice(
            &encode_framed(&Message::Bitfield {
                bits: vec![0xff; PIECES.div_ceil(8) as usize],
            })
            .expect("the bitfield encodes"),
        );
        sock.write_all(&out).expect("the opening exchange is sent");
        sock.flush().ok();

        // Hold the connection while the client reads, then let it go.
        std::thread::sleep(Duration::from_millis(600));
    });

    let dir = std::env::temp_dir().join(format!("underpass-framing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut client = session_for(&dir);
    let plain = underpass_engine::Config::shared();
    plain.set_encryption(underpass_core::EncryptionMode::Off);
    client.share(plain);
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    client.add_known_peer(addr);

    // Dial and read: the handshake and the bitfield arrive together.
    let mut dropped = Vec::new();
    for _ in 0..20 {
        let report = client.tick(Duration::from_millis(10));
        dropped.extend(report.dropped);
        if client.connection_count() > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(
        client.connection_count(),
        1,
        "the connection survived the opening exchange (dropped: {dropped:?})"
    );
    // Give it a few more ticks: the bitfield must not have been left in the
    // buffer as a bogus message.
    for _ in 0..5 {
        let report = client.tick(Duration::from_millis(10));
        dropped.extend(report.dropped);
    }
    assert_eq!(
        client.connection_count(),
        1,
        "and it stays up (dropped: {dropped:?})"
    );
    peer.join().expect("the peer thread ends");
    let _ = std::fs::remove_dir_all(&dir);
}
