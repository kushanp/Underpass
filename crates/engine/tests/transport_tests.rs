//! The TCP transport's send path under back-pressure (FR-15, NFR-7).
//!
//! A non-blocking socket takes only part of a large write when its buffer is
//! full. The transport used to retry the whole frame after such a partial
//! write, sending its first bytes twice and corrupting the stream for every
//! message after it. These tests push far more than the kernel buffers hold
//! through a slow reader and check every frame arrives intact and in order.

use underpass_engine::transport::MAX_SEND_BUFFER;
use underpass_engine::TcpTransport;
use underpass_wire::Message;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const BLOCK: usize = 16 * 1024;

/// A connected pair: our transport, and the raw socket on the far end.
fn pair() -> (TcpTransport, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let client = TcpStream::connect(addr).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    (TcpTransport::from_established(client), server)
}

/// The block payload for message `i`, distinct per message so a misplaced
/// byte shows.
fn block_for(i: u32) -> Vec<u8> {
    (0..BLOCK).map(|j| (i as usize * 31 + j) as u8).collect()
}

#[test]
fn a_backed_up_socket_keeps_every_frame_intact() {
    let (mut tx, mut far) = pair();
    const MESSAGES: u32 = 200; // about 3.2 MiB, far past the socket buffers

    // A slow reader on its own thread: it decodes each frame and checks it.
    let reader = std::thread::spawn(move || {
        let mut got = 0u32;
        let mut len = [0u8; 4];
        while got < MESSAGES {
            if got.is_multiple_of(20) {
                // Fall behind now and then, so the sender's buffer fills.
                std::thread::sleep(Duration::from_millis(20));
            }
            far.read_exact(&mut len).expect("a length prefix");
            let n = u32::from_be_bytes(len) as usize;
            let mut body = vec![0u8; n];
            far.read_exact(&mut body).expect("a frame body");
            match underpass_wire::decode_body(&body).expect("a well-formed frame") {
                Message::Piece { index, begin, block } => {
                    assert_eq!(index, got, "frames arrive in order");
                    assert_eq!(begin, 0);
                    assert!(block == block_for(got), "frame {got} is intact");
                }
                other => panic!("unexpected message {other}"),
            }
            got += 1;
        }
        got
    });

    let deadline = Instant::now() + Duration::from_secs(20);
    for i in 0..MESSAGES {
        // Keep the backlog modest, as the session does, flushing meanwhile.
        while tx.pending_len() > 256 * 1024 {
            tx.flush_pending().expect("the socket stays up");
            assert!(Instant::now() < deadline, "the reader keeps draining");
            std::thread::sleep(Duration::from_millis(1));
        }
        let msg = Message::Piece {
            index: i,
            begin: 0,
            block: block_for(i),
        };
        tx.send_message(&msg).expect("queued");
    }
    while tx.pending_len() > 0 {
        tx.flush_pending().expect("the socket stays up");
        assert!(Instant::now() < deadline, "everything drains");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reader.join().expect("the reader ends"), MESSAGES);
}

#[test]
fn a_peer_that_never_reads_hits_the_cap_instead_of_growing() {
    let (mut tx, _far) = pair();
    let msg = Message::Piece {
        index: 0,
        begin: 0,
        block: vec![0u8; BLOCK],
    };
    let mut refused = false;
    for _ in 0..1000 {
        if tx.send_message(&msg).is_err() {
            refused = true;
            break;
        }
        assert!(tx.pending_len() <= MAX_SEND_BUFFER, "the buffer stays capped");
    }
    assert!(refused, "the transport refuses once the cap is reached");
}

// ---- peer buffer accounting (NFR-5, NFR-7) ----------------------------

use underpass_budget::{Budget, Limits, Pool};
use underpass_engine::transport::CONNECTION_BUFFER_BASELINE;
use std::io::Write;

fn budget(peer_buffers: u64) -> &'static Budget {
    let b = Budget::leaked(Limits::default());
    // set_limit keeps the 8 MiB floor; the tests that need a tight pool
    // build it directly.
    b.set_limit(Pool::PeerBuffers, peer_buffers);
    b
}

#[test]
fn a_metered_connection_reserves_its_buffers_and_gives_them_back() {
    let b = budget(64 << 20);
    let (mut t, mut far) = pair();
    assert!(t.meter(b));
    assert_eq!(b.live_bytes(Pool::PeerBuffers), CONNECTION_BUFFER_BASELINE as u64);

    // A 200 KiB message (a large extension payload, say) has to be held
    // whole, so the receive buffer grows past the baseline, and the budget
    // sees it.
    let big = Message::ExtendedUnknown { id: 3, payload: vec![7u8; 200 * 1024] };
    let frame = underpass_wire::encode_framed(&big).unwrap();
    far.write_all(&frame).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut peak = 0;
    let got = loop {
        peak = peak.max(b.live_bytes(Pool::PeerBuffers));
        if let Some(m) = t.try_read_message().unwrap() {
            break m;
        }
        assert!(Instant::now() < deadline, "the message arrives");
        std::thread::sleep(Duration::from_millis(1));
    };
    peak = peak.max(b.live_bytes(Pool::PeerBuffers));
    assert_eq!(got, big);
    assert!(peak >= 200 * 1024, "the growth was counted: {peak}");
    assert!(t.buffer_capacity() <= t.reserved_bytes(), "nothing uncounted");

    // Once it is consumed and the socket is quiet, the space goes back.
    assert!(t.try_read_message().unwrap().is_none());
    assert!(t.buffer_capacity() <= 64 * 1024, "{}", t.buffer_capacity());
    assert!(b.live_bytes(Pool::PeerBuffers) <= 64 * 1024);
    drop(t);
    assert_eq!(b.live_bytes(Pool::PeerBuffers), 0, "released with the connection");
}

#[test]
fn a_full_peer_buffer_pool_refuses_connections_and_holds_sends() {
    // Room for exactly one baseline.
    let b = Budget::leaked(Limits {
        peer_buffers: CONNECTION_BUFFER_BASELINE as u64,
        ..Limits::default()
    });
    let (mut first, _far1) = pair();
    let (mut second, _far2) = pair();
    assert!(first.meter(b));
    assert!(!second.meter(b), "the second connection is refused");

    // Sends fit the baseline until they do not; then they wait rather than
    // grow past the budget.
    let msg = Message::Piece { index: 0, begin: 0, block: vec![1u8; BLOCK] };
    let mut queued = 0;
    let mut waited = false;
    // Enough that the kernel's own buffer fills first, however large.
    for _ in 0..2000 {
        match first.try_send_message(&msg).unwrap() {
            true => queued += 1,
            false => {
                waited = true;
                break;
            }
        }
    }
    assert!(queued >= 1, "the baseline covers a block");
    assert!(waited, "a send past the budget waits");
    assert!(b.live_bytes(Pool::PeerBuffers) <= CONNECTION_BUFFER_BASELINE as u64);
}
