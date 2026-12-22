//! A connection on the network runtime keeps today's bounds
//! (PLAN-architecture.md A3): a peer that stops reading is dropped at the
//! 1 MiB send cap, and a peer that floods us is held to the reader's credit.

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};
use underpass_engine::link::INITIAL_CREDIT;
use underpass_engine::transport::MAX_SEND_BUFFER;
use underpass_engine::{PeerLink, TcpTransport, TransportError};
use underpass_wire::Message;

/// A link to a loopback socket, and that socket's other end.
fn pair() -> (PeerLink, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (theirs, _) = listener.accept().unwrap();
    let link = TcpTransport::from_established(ours).into_link().expect("the runtime starts");
    (link, theirs)
}

#[test]
fn a_peer_that_stops_reading_is_dropped_at_the_send_cap() {
    let (mut link, _silent) = pair();
    let block = Message::Piece { index: 0, begin: 0, block: vec![7; 16 * 1024] };
    let started = Instant::now();
    let mut sent = 0u64;
    let error = loop {
        assert!(started.elapsed() < Duration::from_secs(30), "never dropped after {sent} bytes");
        match link.try_send_message(&block) {
            Ok(true) => sent += 16 * 1024,
            Ok(false) => panic!("unmetered links always have room"),
            Err(e) => break e,
        }
        assert!(link.pending_len() <= MAX_SEND_BUFFER, "{} queued", link.pending_len());
        // Let the writer fill the kernel's buffers, as a real tick would.
        if sent.is_multiple_of(256 * 1024) {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(matches!(&error, TransportError::Io(e) if e.to_string().contains("not reading")), "{error}");
    assert!(link.pending_len() + 16 * 1024 + 13 > MAX_SEND_BUFFER);
}

#[test]
fn a_flooding_peer_is_held_to_the_credit() {
    let (mut link, mut flood) = pair();
    flood.set_write_timeout(Some(Duration::from_millis(200))).unwrap();
    let writer = std::thread::spawn(move || {
        // `have` messages as fast as the socket takes them.
        let mut burst = Vec::new();
        for i in 0..4096u32 {
            burst.extend_from_slice(&[0, 0, 0, 5, 4]);
            burst.extend_from_slice(&i.to_be_bytes());
        }
        let until = Instant::now() + Duration::from_millis(1500);
        let mut written = 0usize;
        while Instant::now() < until {
            if let Ok(n) = flood.write(&burst) {
                written += n;
            }
        }
        (written, flood)
    });
    // The session takes nothing for a while: the reader stops at its credit.
    std::thread::sleep(Duration::from_millis(500));
    assert!(link.read_held() <= link.read_credit(), "{} held", link.read_held());
    assert_eq!(link.read_credit(), INITIAL_CREDIT, "nothing grows it while unread");
    // Then it takes them: the credit grows, but what is held never passes it.
    let mut taken = 0usize;
    let until = Instant::now() + Duration::from_millis(800);
    while Instant::now() < until {
        while let Ok(Some(_)) = link.try_read_message() {
            taken += 1;
            assert!(link.read_held() <= link.read_credit());
        }
        assert!(link.read_credit() <= 2 * 1024 * 1024, "credit {}", link.read_credit());
        std::thread::sleep(Duration::from_millis(1));
    }
    let (written, _flood) = writer.join().unwrap();
    assert!(taken > 0 && written > INITIAL_CREDIT * 4, "taken {taken}, written {written}");
}
