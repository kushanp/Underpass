//! A magnet's metadata, fetched from a peer over a real socket (FR-21).
//!
//! The peer here is scripted to behave like a real client: it advertises
//! `ut_metadata` under an id of its own choosing, which is what proves the
//! client addresses requests with *that* id rather than its own, and the bytes
//! it assembles are checked to hash to the magnet's info hash.

use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::metadata_exchange::{MetadataExchange, Step, ASSEMBLER_PIECE_SIZE};
use underpass_engine::{Session, SessionConfig};
use underpass_wire::{build_handshake, decode_body, encode_framed, Message};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The info hash the magnet names: SHA-1 of the information dictionary, which
/// is exactly what the metadata exchange has to end up as (BEP 9).
fn info_hash(blob: &[u8]) -> [u8; 20] {
    underpass_hash::hash_piece_v1(blob)
}

/// The id the scripted peer uses for `ut_metadata`, deliberately not ours.
const PEER_METADATA_ID: u8 = 5;
/// Our own id, which is what the peer must address its replies with.
const OUR_METADATA_ID: u8 = 1;

/// A multi-file information dictionary, large enough to span three pieces.
fn metadata_blob() -> Vec<u8> {
    use underpass_core::bencode::{Dict, Value};
    let mut entries = Vec::new();
    for i in 0..1200u32 {
        let mut entry = Dict::new();
        entry.insert_str("length", Value::Int(1));
        entry.insert_str(
            "path",
            Value::List(vec![Value::Bytes(format!("file{i:04}.bin").into_bytes().into())]),
        );
        entries.push(Value::Dict(entry));
    }
    let mut info = Dict::new();
    info.insert_str("files", Value::List(entries));
    info.insert_str("name", Value::Bytes(b"big".to_vec().into()));
    info.insert_str("piece length", Value::Int(ASSEMBLER_PIECE_SIZE as i64));
    info.insert_str(
        "pieces",
        Value::Bytes(
            underpass_hash::hash_piece_v1(&vec![0u8; ASSEMBLER_PIECE_SIZE])
                .to_vec()
                .into(),
        ),
    );
    underpass_core::bencode::encode(&Value::Dict(info))
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-meta-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

/// A session for a magnet: an empty geometry whose info hash is the magnet's.
fn magnet_session(dir: &std::path::Path, info_hash: [u8; 20]) -> Session {
    let geometry = Geometry::new(
        ASSEMBLER_PIECE_SIZE as u32,
        0,
        vec![FileSpec {
            relative: "pending".into(),
            length: 0,
            offset: 0,
        }],
    );
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).expect("store"));
    let engine = underpass_engine::TorrentEngine::new(
        store,
        &geometry,
        info_hash,
        vec![],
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

/// Read one framed message, or the reason it could not be read.
fn read_framed(sock: &mut std::net::TcpStream) -> Result<Message, String> {
    let mut len = [0u8; 4];
    sock.read_exact(&mut len).map_err(|e| format!("header: {e}"))?;
    let len = u32::from_be_bytes(len);
    if len as u64 > underpass_wire::MAX_ABSOLUTE_BYTES as u64 {
        return Err(format!("oversized message: {len}"));
    }
    let mut body = vec![0u8; len as usize];
    sock.read_exact(&mut body).map_err(|e| format!("body: {e}"))?;
    decode_body(&body).map_err(|e| format!("decode: {e}"))
}

/// A real-shaped peer that serves metadata. Returns a description of the first
/// thing that was not BEP 9, or an empty string when it all held.
fn peer_script(listener: TcpListener, blob: Vec<u8>, want_hash: [u8; 20]) -> String {
    let Ok((mut sock, _)) = listener.accept() else {
        return "the client never connected".into();
    };
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok();

    let mut hs = [0u8; 68];
    if sock.read_exact(&mut hs).is_err() {
        return "the client did not handshake".into();
    }
    if hs[28..48] != want_hash {
        return "the client named another torrent".into();
    }
    if hs[25] & 0x10 == 0 {
        return "the client did not advertise the extension protocol".into();
    }

    let mut reserved = [0u8; 8];
    reserved[5] = 0x10;
    reserved[6..8].copy_from_slice(&12345u16.to_be_bytes());
    let mut out = build_handshake(want_hash, reserved, [0xBB; 20]);
    for msg in [
        Message::Bitfield { bits: vec![0] },
        Message::unchoke(),
        Message::interested(),
    ] {
        out.extend_from_slice(&encode_framed(&msg).expect("encodes"));
    }
    // Our extension handshake: we name our own id for ut_metadata, which the
    // client has to use when asking us.
    let mut map = underpass_core::bencode::Dict::new();
    map.insert_str(
        "ut_metadata",
        underpass_core::bencode::Value::Int(i64::from(PEER_METADATA_ID)),
    );
    let mut top = underpass_core::bencode::Dict::new();
    top.insert_str("m", underpass_core::bencode::Value::Dict(map));
    let handshake = underpass_core::bencode::encode(&underpass_core::bencode::Value::Dict(top));
    out.extend_from_slice(
        &encode_framed(&Message::Extended { id: 0, payload: handshake }).expect("encodes"),
    );
    if sock.write_all(&out).is_err() {
        return "the opening exchange could not be sent".into();
    }

    let mut saw_client_handshake = false;
    let mut served = 0u32;
    // The client is done with us when it stops talking.
    while let Ok(msg) = read_framed(&mut sock) {
        match msg {
            Message::Extended { id: 0, payload }
            | Message::ExtendedUnknown { id: 0, payload } => {
                match underpass_wire::metadata::decode_handshake(&payload).map(|(id, _)| id) {
                    Some(OUR_METADATA_ID) => saw_client_handshake = true,
                    other => return format!("the client advertised {other:?} for ut_metadata"),
                }
            }
            Message::Extended { id, payload } | Message::ExtendedUnknown { id, payload } => {
                if !saw_client_handshake {
                    return "the client asked for metadata before its own handshake".into();
                }
                if id != PEER_METADATA_ID {
                    return format!("the client used id {id}, not the {PEER_METADATA_ID} we named");
                }
                match underpass_wire::metadata::decode(&payload) {
                    Ok(underpass_wire::metadata::Message::Request { piece, .. }) => {
                        let total = blob.len() as u32;
                        let Some((start, end)) = underpass_wire::metadata::piece_range(total, piece) else {
                            return format!("the client asked for piece {piece}, which is past the end");
                        };
                        let reply = underpass_wire::metadata::encode_data(piece, total, &blob[start..end]);
                        // Replies are addressed with the id the client named.
                        let msg = Message::Extended {
                            id: OUR_METADATA_ID,
                            payload: reply,
                        };
                        if sock.write_all(&encode_framed(&msg).expect("encodes")).is_err() {
                            return "the metadata reply could not be sent".into();
                        }
                        served += 1;
                    }
                    other => return format!("expected a metadata request, got {other:?}"),
                }
            }
            // Keep-alives, bitfields, interest: nothing to check here.
            _ => {}
        }
        if served as usize >= blob.len().div_ceil(ASSEMBLER_PIECE_SIZE) {
            // Everything the blob needs has been sent; the client may still be
            // reading, so give it a moment before closing.
            std::thread::sleep(Duration::from_millis(200));
            break;
        }
    }
    if !saw_client_handshake {
        return "the client never sent its extension handshake".into();
    }
    String::new()
}

#[test]
fn a_magnet_fetches_its_metadata_from_a_peer() {
    let blob = metadata_blob();
    let hash = info_hash(&blob);
    assert!(
        blob.len() > ASSEMBLER_PIECE_SIZE,
        "the fixture spans several pieces"
    );

    // The scripted peer speaks the plain protocol and takes one connection,
    // so the client must not spend that connection offering encryption.
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let peer_blob = blob.clone();
    let peer = std::thread::spawn(move || peer_script(listener, peer_blob, hash));

    let dir = scratch("fetch");
    let mut session = magnet_session(&dir, hash);
    let plain = underpass_engine::Config::shared();
    plain.set_encryption(underpass_core::EncryptionMode::Off);
    session.share(plain);
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    session.add_known_peer(addr);

    // Drive the exchange the way the engine's loop does: drain what the peers
    // sent, then ask whoever offered metadata for the next missing piece.
    let mut exchange = MetadataExchange::new();
    let mut resolved = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while resolved.is_none() && Instant::now() < deadline {
        session.tick(Duration::from_millis(20));
        while let Some((_peer, id, payload)) = session.engine.take_extension() {
            if id != OUR_METADATA_ID {
                continue;
            }
            if let Step::Complete(t) = exchange.on_message(&payload) {
                resolved = Some(*t);
            }
        }
        let live = session.live_peers();
        exchange.prune(&live);
        if let Some(piece) = exchange.next_request() {
            if let Some((peer, ext_id, claimed_size)) = session.metadata_peers().first().copied() {
                // The peer announces the size it holds, exactly as BEP 9 says.
                if exchange.total() == 0 {
                    if let Some(size) = claimed_size {
                        if let Ok(sized) = MetadataExchange::with_size(size) {
                            exchange = sized;
                        }
                    }
                }
                exchange.mark_requested(piece, peer);
                let payload = underpass_wire::metadata::encode_request(piece);
                session.send_extension(peer, ext_id, payload);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(peer.join().expect("the peer thread ends"), "");
    let torrent = resolved.expect("the metadata arrived");
    assert_eq!(torrent.info_hash, hash, "it is the magnet's torrent");
    assert_eq!(torrent.name, "big");
    assert_eq!(torrent.files.len(), 1200, "every file came through");
    assert!(exchange.have() > 0 || exchange.total() > 0, "the blob was assembled");
    let _ = std::fs::remove_dir_all(&dir);
}
