//! A UDP tracker on the loopback interface: the BEP 15 exchange against a real
//! socket, through the same [`Announcer`] path the engine uses (FR-20, FR-22).

use underpass_tracker::{Announce, Announcer};
use std::net::UdpSocket;
use std::thread;

/// The protocol id every connect request starts with (BEP 15).
const PROTOCOL_ID: u64 = 0x0000_0417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_SCRAPE: u32 = 2;
const ACTION_ERROR: u32 = 3;
/// The connection id the fake tracker hands out.
const CONNECTION_ID: u64 = 0x1122_3344_5566_7788;
/// The info hash and peer id the client announces with.
const INFO_HASH: [u8; 20] = [0x11; 20];
const PEER_ID: [u8; 20] = [0x22; 20];
const PORT: u16 = 6881;

/// What the fake tracker should do with the announce it receives.
#[derive(Clone, Copy, PartialEq)]
enum Reply {
    /// A normal announce reply with two peers.
    Peers,
    /// The tracker's error action, with a message.
    Refuse,
}

/// Run a fake tracker for one connect plus one request, and return what it
/// saw. The returned string is empty when every check passed.
fn fake_tracker(socket: UdpSocket, reply: Reply, expect_request_action: u32) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        // --- connect --------------------------------------------------
        let Ok((n, from)) = socket.recv_from(&mut buf) else {
            return "the connect was not received".to_string();
        };
        if n != 16 {
            return format!("the connect request was {n} bytes, expected 16");
        }
        let protocol = u64::from_be_bytes(buf[0..8].try_into().unwrap());
        if protocol != PROTOCOL_ID {
            return format!("the connect carried protocol id {protocol:#x}");
        }
        if u32::from_be_bytes(buf[8..12].try_into().unwrap()) != ACTION_CONNECT {
            return "the connect carried the wrong action".to_string();
        }
        let mut connect_reply = Vec::new();
        connect_reply.extend_from_slice(&ACTION_CONNECT.to_be_bytes());
        connect_reply.extend_from_slice(&buf[12..16]);
        connect_reply.extend_from_slice(&CONNECTION_ID.to_be_bytes());
        if socket.send_to(&connect_reply, from).is_err() {
            return "the connect reply could not be sent".to_string();
        }

        // --- the request the test is about ----------------------------
        let Ok((n, from)) = socket.recv_from(&mut buf) else {
            return "the request was not received".to_string();
        };
        let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
        if action != expect_request_action {
            return format!("the request carried action {action}, expected {expect_request_action}");
        }
        let connection_id = u64::from_be_bytes(buf[0..8].try_into().unwrap());
        if connection_id != CONNECTION_ID {
            return format!("the request used connection id {connection_id:#x}");
        }
        let transaction = u32::from_be_bytes(buf[12..16].try_into().unwrap());

        let mut response = Vec::new();
        if reply == Reply::Refuse {
            response.extend_from_slice(&ACTION_ERROR.to_be_bytes());
            response.extend_from_slice(&transaction.to_be_bytes());
            response.extend_from_slice(b"torrent not authorised");
            if socket.send_to(&response, from).is_err() {
                return "the error reply could not be sent".to_string();
            }
            return String::new();
        }

        if action == ACTION_ANNOUNCE {
            if n != 98 {
                return format!("the announce request was {n} bytes, expected 98");
            }
            if buf[16..36] != INFO_HASH {
                return "the announce carried a different info hash".to_string();
            }
            if buf[36..56] != PEER_ID {
                return "the announce carried a different peer id".to_string();
            }
            let port = u16::from_be_bytes(buf[96..98].try_into().unwrap());
            if port != PORT {
                return format!("the announce carried port {port}");
            }
            if u32::from_be_bytes(buf[80..84].try_into().unwrap()) != 2 {
                return "the announce did not carry the started event".to_string();
            }
            response.extend_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
            response.extend_from_slice(&transaction.to_be_bytes());
            response.extend_from_slice(&900u32.to_be_bytes()); // interval
            response.extend_from_slice(&7u32.to_be_bytes()); // leechers
            response.extend_from_slice(&3u32.to_be_bytes()); // seeders
            response.extend_from_slice(&[203, 0, 113, 5, 0x1A, 0xE1]); // 203.0.113.5:6881
            response.extend_from_slice(&[198, 51, 100, 9, 0xC8, 0xD5]); // 198.51.100.9:51413
        } else if action == ACTION_SCRAPE {
            if n != 16 + 20 {
                return format!("the scrape request was {n} bytes, expected 36");
            }
            if buf[16..36] != INFO_HASH {
                return "the scrape carried a different info hash".to_string();
            }
            response.extend_from_slice(&ACTION_SCRAPE.to_be_bytes());
            response.extend_from_slice(&transaction.to_be_bytes());
            response.extend_from_slice(&9u32.to_be_bytes()); // seeders
            response.extend_from_slice(&100u32.to_be_bytes()); // completed
            response.extend_from_slice(&3u32.to_be_bytes()); // leechers
        }
        if socket.send_to(&response, from).is_err() {
            return "the reply could not be sent".to_string();
        }
        String::new()
    })
}

fn tracker_url(socket: &UdpSocket) -> String {
    format!("udp://{}/announce", socket.local_addr().unwrap())
}

fn announcer(url: &str) -> Announcer {
    Announcer::new(
        Announce::new(INFO_HASH, PEER_ID, PORT, 4096),
        vec![(url.to_string(), 0)],
        0,
    )
}

#[test]
fn an_announce_over_udp_returns_the_trackers_peers() {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("the fake tracker binds");
    let url = tracker_url(&socket);
    let tracker = fake_tracker(socket, Reply::Peers, ACTION_ANNOUNCE);

    let outcome = announcer(&url)
        .announce_once(&url)
        .expect("the announce succeeds");

    assert_eq!(
        tracker.join().expect("the tracker thread ends"),
        "",
        "the tracker saw what the protocol requires"
    );
    assert_eq!(
        outcome.peers,
        vec!["203.0.113.5:6881", "198.51.100.9:51413"]
    );
    assert_eq!(outcome.interval, 900);
    assert_eq!(outcome.seeds, Some(3));
    assert_eq!(outcome.leechers, Some(7));
    assert!(!outcome.is_failure());
}

#[test]
fn a_refusal_over_udp_is_reported_as_a_failure() {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("the fake tracker binds");
    let url = tracker_url(&socket);
    let tracker = fake_tracker(socket, Reply::Refuse, ACTION_ANNOUNCE);

    let outcome = announcer(&url)
        .announce_once(&url)
        .expect("a refused announce is still an answer");

    assert_eq!(tracker.join().expect("the tracker thread ends"), "");
    assert!(outcome.is_failure());
    assert_eq!(outcome.failure.as_deref(), Some("torrent not authorised"));
}

#[test]
fn a_scrape_over_udp_returns_the_swarm_counts() {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("the fake tracker binds");
    let url = tracker_url(&socket);
    let tracker = fake_tracker(socket, Reply::Peers, ACTION_SCRAPE);

    let scraped = announcer(&url)
        .scrape_once(&url)
        .expect("the scrape succeeds");

    assert_eq!(tracker.join().expect("the tracker thread ends"), "");
    assert_eq!(scraped.seeds, 9);
    assert_eq!(scraped.downloaded, 100);
    assert_eq!(scraped.peers, 3);
}

#[test]
fn an_http_tracker_is_not_answered_over_udp() {
    // The dispatch is by scheme, so a URL the UDP module does not own must not
    // reach it: an unresolvable http name fails as HTTP, not as a timeout.
    let announcer = announcer("http://127.0.0.1:9/announce");
    match announcer.announce_once("http://127.0.0.1:9/announce") {
        Err(e) => assert!(
            !e.to_string().contains("did not answer"),
            "it failed as HTTP: {e}"
        ),
        Ok(outcome) => panic!("an announce to a closed HTTP port cannot succeed: {outcome:?}"),
    }
}
