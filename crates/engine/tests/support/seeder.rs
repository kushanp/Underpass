//! A local seeder that speaks the real peer protocol (FR-15).
//!
//! The engine test drives this over a real TCP socket: handshake, bitfield,
//! interested/unchoke, then a `request` answered with a real `piece`. This is
//! the end-to-end proof that a peer can serve data the client accepts,
//! verifies, and writes to disk.

use underpass_wire::{decode_body, encode_framed, Message};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

/// Serve one connection: complete the handshake and answer the first request.
///
/// Returns the block that was sent, so the test can check it.
pub fn serve_one(
    listener: TcpListener,
    payload: &[u8],
    piece_len: usize,
    info_hash: [u8; 20],
) -> std::io::Result<(u32, u32, usize, Vec<u8>)> {
    let (mut sock, _) = listener.accept()?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;

    // Read the client's 68-byte handshake and check it names the torrent.
    let mut hs = [0u8; 68];
    sock.read_exact(&mut hs)?;
    if hs[28..48] != info_hash {
        return Err(std::io::Error::other("the client named another torrent"));
    }
    // Reply with ours.
    sock.write_all(&underpass_wire::build_handshake(info_hash, [0u8; 8], [0xBB; 20]))?;

    // Announce what we hold and that we are ready to send: bitfield, unchoke,
    // interest. A client holds its requests until it has seen all three
    // (BEP 3), so sending fewer would stall it.
    let bits = underpass_wire::bitfield(1, |_| true);
    write_msg(&mut sock, &Message::Bitfield { bits })?;
    write_msg(&mut sock, &Message::unchoke())?;
    write_msg(&mut sock, &Message::interested())?;

    // Serve requests until the client disconnects. A 256 KiB piece needs
    // several blocks, so the seeder keeps answering rather than sending one.
    let mut len_buf = [0u8; 4];
    let mut last: Option<(u32, u32, usize, Vec<u8>)> = None;
    loop {
        if sock.read_exact(&mut len_buf).is_err() {
            break; // the client closed, which means it is done
        }
        let len = u32::from_be_bytes(len_buf);
        if len == 0 {
            continue; // keep-alive
        }
        let mut body = vec![0u8; len as usize];
        if sock.read_exact(&mut body).is_err() {
            break;
        }
        let decoded = match decode_body(&body) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if let Message::Request { index, begin, length } = decoded {
            let start = index as usize * piece_len + begin as usize;
            let end = (start + length as usize).min(payload.len());
            let block = payload[start..end].to_vec();
            let sent_len = block.len();
            write_msg(
                &mut sock,
                &Message::Piece { index, begin, block: block.clone() },
            )?;
            last = Some((index, begin, sent_len, block));
        }
    }
    last.ok_or_else(|| std::io::Error::other("the client never requested a block"))
}

fn write_msg(sock: &mut TcpStream, msg: &Message) -> std::io::Result<()> {
    // A message that cannot be encoded is a test bug, so it surfaces loudly
    // rather than being folded into an I/O error.
    let bytes = encode_framed(msg).expect("the message encodes");
    sock.write_all(&bytes)?;
    sock.flush()
}

/// Start a seeder on an ephemeral port.
/// What the seeder served: the piece, the offset, and the bytes sent.
pub type Served = std::io::Result<(u32, u32, usize, Vec<u8>)>;

pub fn spawn(
    payload: Vec<u8>,
    piece_len: usize,
    info_hash: [u8; 20],
) -> (u16, thread::JoinHandle<Served>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the seeder binds");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || serve_one(listener, &payload, piece_len, info_hash));
    (port, handle)
}
