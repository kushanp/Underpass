//! BEP 15: announce and scrape over UDP (FR-20, FR-22).
//!
//! A UDP tracker answers a fixed-size binary protocol rather than HTTP: a
//! connect handshake returns a connection id that is good for a minute, and
//! then an announce or scrape is one request and one reply. The exchange is
//! blocking, for the same reason the HTTP client is: the engine performs
//! announces on its own thread, never on the UI thread (FR-42).
//!
//! Two deliberate departures from the BEP:
//!
//! - Its retransmission schedule (15 s, then 30 s, 60 s, …) would hold the
//!   engine's tick for minutes on a tracker that is simply gone, so a request
//!   is sent [`ATTEMPTS`] times with [`ATTEMPT_TIMEOUT`] between sends. The
//!   announce scheduler's own backoff then takes over (NFR-20).
//! - A tracker error is handled by what the caller can do with it: an announce
//!   error becomes an [`Outcome`] with a `failure` message, exactly as a
//!   bencode `failure reason` does, while a connect or scrape error is a
//!   [`TrackerError`] because there is no result to hang a message on.
//!
//! The reply buffer is a fixed array, so a hostile or oversized datagram is
//! bounded by the socket rather than by the allocator (NFR-25).

use crate::announce::{Announce, Event};
use crate::announcer::Outcome;
use crate::http::{TrackerError, Url};
use crate::ScrapeResult;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The magic constant every connect request starts with (BEP 15).
const PROTOCOL_ID: u64 = 0x0000_0417_2710_1980;
/// The action field of each packet type.
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_SCRAPE: u32 = 2;
const ACTION_ERROR: u32 = 3;
/// The event field of an announce request (BEP 15 has its own numbering).
const EVENT_NONE: u32 = 0;
const EVENT_COMPLETED: u32 = 1;
const EVENT_STARTED: u32 = 2;
const EVENT_STOPPED: u32 = 3;
/// A datagram larger than this is refused; the reply buffer is exactly this
/// large, so nothing is allocated per packet (NFR-25).
const MAX_PACKET: usize = 4096;
/// How many times a request is sent before the tracker counts as unreachable.
const ATTEMPTS: u32 = 3;
/// How long one attempt waits for its reply.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
/// An announce request is 98 bytes, a connect request or reply 16.
const ANNOUNCE_REQUEST_LEN: usize = 98;
/// IPv4 peers in an announce reply are 6 bytes each.
const PEER_V4_LEN: usize = 6;
/// A scrape reply carries 12 bytes per info hash.
const SCRAPE_ENTRY_LEN: usize = 12;
/// The most info hashes one scrape may ask about (BEP 15).
const MAX_SCRAPE_HASHES: usize = 74;
/// The longest tracker message kept from an error packet.
const MAX_MESSAGE_LEN: usize = 200;

/// True when a tracker URL is one this module speaks.
pub fn is_udp_url(url: &str) -> bool {
    url.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("udp"))
}

/// Announce to `tracker` and return what it answered (FR-20).
pub fn announce(tracker: &str, request: &Announce) -> Result<Outcome, TrackerError> {
    announce_within(tracker, request, ATTEMPT_TIMEOUT, ATTEMPTS)
}

/// [`announce`], sending each packet `attempts` times and waiting `timeout`
/// for each reply.
///
/// A `stopped` announce sends each packet once with a short wait: nobody
/// needs its answer, and an exit must not hang on a tracker that is gone.
pub fn announce_within(
    tracker: &str,
    request: &Announce,
    timeout: Duration,
    attempts: u32,
) -> Result<Outcome, TrackerError> {
    let socket = connect(tracker)?;
    let transaction = transaction_id();
    let reply = exchange(&socket, &connect_request(transaction), timeout, attempts)?;
    let connection_id = parse_connect(&reply, transaction)?;
    let transaction = transaction_id();
    let packet = announce_request(connection_id, transaction, request);
    let reply = exchange(&socket, &packet, timeout, attempts)?;
    parse_announce(&reply, transaction)
}

/// Scrape `hashes` from `tracker`, one result per hash in the order given
/// (FR-22).
pub fn scrape(tracker: &str, hashes: &[[u8; 20]]) -> Result<Vec<ScrapeResult>, TrackerError> {
    if hashes.is_empty() || hashes.len() > MAX_SCRAPE_HASHES {
        return Err(TrackerError::Malformed("a scrape carries 1 to 74 info hashes"));
    }
    let socket = connect(tracker)?;
    let connection_id = handshake(&socket)?;
    let transaction = transaction_id();
    let packet = scrape_request(connection_id, transaction, hashes);
    let reply = exchange(&socket, &packet, ATTEMPT_TIMEOUT, ATTEMPTS)?;
    parse_scrape(&reply, transaction, hashes)
}

/// Resolve the tracker and bind a socket connected to it, so the kernel drops
/// datagrams from anyone else before they are read.
fn connect(tracker: &str) -> Result<underpass_net::PacketSocket, TrackerError> {
    let url = Url::parse(tracker)?;
    if !url.scheme.eq_ignore_ascii_case("udp") {
        return Err(TrackerError::UnsupportedScheme(url.scheme));
    }
    let addrs: Vec<SocketAddr> = underpass_net::stack().resolve(&url.host,url.port).map_err(TrackerError::Io)?;
    // A v4 announce carries v4 peers, so a v4 route is preferred when the name
    // resolves to both.
    let addr = addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| TrackerError::BadUrl(tracker.to_string()))?;
    let local: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().expect("a valid v4 address")
    } else {
        "[::]:0".parse().expect("a valid v6 address")
    };
    let mut socket = underpass_net::stack().packets(local).map_err(TrackerError::Io)?;
    socket.connect(addr).map_err(TrackerError::Io)?;
    Ok(socket)
}

/// The connect handshake, whose reply carries the connection id.
fn handshake(socket: &underpass_net::PacketSocket) -> Result<u64, TrackerError> {
    let transaction = transaction_id();
    let reply = exchange(
        socket,
        &connect_request(transaction),
        ATTEMPT_TIMEOUT,
        ATTEMPTS,
    )?;
    parse_connect(&reply, transaction)
}

/// Send a request and wait for its reply, resending while no reply arrives.
///
/// The socket is connected, so a datagram from anyone but the tracker is
/// filtered out by the kernel.
fn exchange(
    socket: &underpass_net::PacketSocket,
    packet: &[u8],
    timeout: Duration,
    attempts: u32,
) -> Result<Vec<u8>, TrackerError> {
    socket
        .set_read_timeout(Some(timeout))
        .map_err(TrackerError::Io)?;
    let mut buf = [0u8; MAX_PACKET];
    for _ in 0..attempts.max(1) {
        socket.send(packet).map_err(TrackerError::Io)?;
        match socket.recv(&mut buf) {
            Ok(n) => return Ok(buf[..n].to_vec()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                // No reply yet: send again, which is what BEP 15 asks for.
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                // ICMP said the port is closed, so resending cannot help.
                return Err(TrackerError::Io(e));
            }
            Err(e) => return Err(TrackerError::Io(e)),
        }
    }
    Err(TrackerError::Timeout)
}

/// A transaction id, so a reply can be matched to its request.
///
/// It is derived from the clock rather than being a plain counter, so it is
/// not guessable by an off-path attacker.
fn transaction_id() -> u32 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    nanos ^ (tick as u32).wrapping_mul(0x9E37_79B9)
}

/// The 16-byte connect request: protocol id, action, transaction.
fn connect_request(transaction: u32) -> [u8; 16] {
    let mut packet = [0u8; 16];
    packet[..8].copy_from_slice(&PROTOCOL_ID.to_be_bytes());
    packet[8..12].copy_from_slice(&ACTION_CONNECT.to_be_bytes());
    packet[12..16].copy_from_slice(&transaction.to_be_bytes());
    packet
}

/// The 98-byte announce request (BEP 15).
fn announce_request(
    connection_id: u64,
    transaction: u32,
    request: &Announce,
) -> [u8; ANNOUNCE_REQUEST_LEN] {
    let mut packet = [0u8; ANNOUNCE_REQUEST_LEN];
    packet[0..8].copy_from_slice(&connection_id.to_be_bytes());
    packet[8..12].copy_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
    packet[12..16].copy_from_slice(&transaction.to_be_bytes());
    packet[16..36].copy_from_slice(&request.info_hash);
    packet[36..56].copy_from_slice(&request.peer_id);
    packet[56..64].copy_from_slice(&request.downloaded.to_be_bytes());
    packet[64..72].copy_from_slice(&request.left.to_be_bytes());
    packet[72..80].copy_from_slice(&request.uploaded.to_be_bytes());
    packet[80..84].copy_from_slice(&event_code(request.event).to_be_bytes());
    // Bytes 84..88 are the client's IP address, left zero: the tracker uses
    // the datagram's source address. The key identifies this client if its
    // address changes; the peer id's last four bytes are random per run and
    // stable within one, which is what the field wants.
    packet[88..92].copy_from_slice(&key_of(&request.peer_id).to_be_bytes());
    let want = request.numwant.unwrap_or(-1).clamp(-1, 200) as i32;
    packet[92..96].copy_from_slice(&want.to_be_bytes());
    packet[96..98].copy_from_slice(&request.port.to_be_bytes());
    packet
}

/// The connect request, action 2, and one 20-byte hash per entry.
fn scrape_request(connection_id: u64, transaction: u32, hashes: &[[u8; 20]]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(16 + hashes.len() * 20);
    packet.extend_from_slice(&connection_id.to_be_bytes());
    packet.extend_from_slice(&ACTION_SCRAPE.to_be_bytes());
    packet.extend_from_slice(&transaction.to_be_bytes());
    for hash in hashes {
        packet.extend_from_slice(hash);
    }
    packet
}

/// The BEP 15 event code for an announce.
fn event_code(event: Event) -> u32 {
    match event {
        Event::None => EVENT_NONE,
        Event::Completed => EVENT_COMPLETED,
        Event::Started => EVENT_STARTED,
        Event::Stopped => EVENT_STOPPED,
    }
}

/// The four-byte client key, taken from the random end of the peer id.
fn key_of(peer_id: &[u8; 20]) -> u32 {
    u32::from_be_bytes([peer_id[16], peer_id[17], peer_id[18], peer_id[19]])
}

/// Split a reply into its action, transaction id, and the rest.
fn header(packet: &[u8]) -> Result<(u32, u32, &[u8]), TrackerError> {
    if packet.len() < 8 {
        return Err(TrackerError::Malformed("the reply is shorter than a header"));
    }
    let action = u32::from_be_bytes([packet[0], packet[1], packet[2], packet[3]]);
    let transaction = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    Ok((action, transaction, &packet[8..]))
}

/// The message in an error packet, bounded and without a trailing NUL.
fn error_message(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim_end_matches('\0');
    trimmed.chars().take(MAX_MESSAGE_LEN).collect()
}

/// Read the connect reply: just the connection id.
fn parse_connect(packet: &[u8], transaction: u32) -> Result<u64, TrackerError> {
    let (action, id, body) = header(packet)?;
    if action == ACTION_ERROR {
        return Err(TrackerError::Tracker(error_message(body)));
    }
    if action != ACTION_CONNECT {
        return Err(TrackerError::Malformed("the tracker answered with the wrong action"));
    }
    if id != transaction {
        return Err(TrackerError::Malformed("the reply carries a different transaction id"));
    }
    if body.len() < 8 {
        return Err(TrackerError::Malformed("the connect reply has no connection id"));
    }
    Ok(u64::from_be_bytes(body[..8].try_into().unwrap_or_default()))
}

/// Read an announce reply: interval, swarm counts, then compact IPv4 peers.
fn parse_announce(packet: &[u8], transaction: u32) -> Result<Outcome, TrackerError> {
    let (action, id, body) = header(packet)?;
    if action == ACTION_ERROR {
        // The tracker refused the announce, which is the same shape of answer
        // as an HTTP body with a `failure reason` (FR-14).
        return Ok(Outcome {
            failure: Some(error_message(body)),
            ..Default::default()
        });
    }
    if id != transaction {
        return Err(TrackerError::Malformed("the reply carries a different transaction id"));
    }
    if action != ACTION_ANNOUNCE {
        return Err(TrackerError::Malformed("the tracker answered with the wrong action"));
    }
    if body.len() < 12 {
        return Err(TrackerError::Malformed("the announce reply is too short"));
    }
    let interval = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as u64;
    let leechers = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as i64;
    let seeds = u32::from_be_bytes([body[8], body[9], body[10], body[11]]) as i64;

    let mut peers = Vec::with_capacity(body.len().saturating_sub(12) / PEER_V4_LEN);
    for chunk in body[12..].as_chunks::<PEER_V4_LEN>().0 {
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port == 0 {
            continue;
        }
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        peers.push(format!("{ip}:{port}"));
    }
    Ok(Outcome {
        peers,
        seeds: Some(seeds),
        leechers: Some(leechers),
        // A hostile interval must not force a re-announce storm (NFR-20).
        interval: interval.clamp(crate::MIN_INTERVAL, 24 * 3600),
        failure: None,
        warning: None,
    })
}

/// Read a scrape reply: one seeders/completed/leechers triple per hash.
fn parse_scrape(
    packet: &[u8],
    transaction: u32,
    hashes: &[[u8; 20]],
) -> Result<Vec<ScrapeResult>, TrackerError> {
    let (action, id, body) = header(packet)?;
    if action == ACTION_ERROR {
        return Err(TrackerError::Tracker(error_message(body)));
    }
    if id != transaction {
        return Err(TrackerError::Malformed("the reply carries a different transaction id"));
    }
    if action != ACTION_SCRAPE {
        return Err(TrackerError::Malformed("the tracker answered with the wrong action"));
    }
    if body.len() < hashes.len() * SCRAPE_ENTRY_LEN {
        return Err(TrackerError::Malformed("the scrape reply is short of entries"));
    }
    let mut out = Vec::with_capacity(hashes.len());
    for entry in body.as_chunks::<SCRAPE_ENTRY_LEN>().0.iter().take(hashes.len()) {
        let int = |i: usize| i32::from_be_bytes([entry[i], entry[i + 1], entry[i + 2], entry[i + 3]]) as i64;
        out.push(ScrapeResult {
            seeds: int(0),
            downloaded: int(4),
            peers: int(8),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> Announce {
        let mut request = Announce::new([0x11; 20], [0x22; 20], 6881, 4096);
        request.downloaded = 1024;
        request.uploaded = 2048;
        request.event = Event::Started;
        request
    }

    fn be32(value: u32) -> [u8; 4] {
        value.to_be_bytes()
    }

    #[test]
    fn a_connect_request_carries_the_protocol_id() {
        let packet = connect_request(0xAABB_CCDD);
        assert_eq!(&packet[..8], &PROTOCOL_ID.to_be_bytes());
        assert_eq!(&packet[8..12], &be32(ACTION_CONNECT));
        assert_eq!(&packet[12..16], &be32(0xAABB_CCDD));
    }

    #[test]
    fn an_announce_request_carries_every_field() {
        let request = sample_request();
        let packet = announce_request(0x0102_0304_0506_0708, 0x09AB, &request);
        assert_eq!(packet.len(), ANNOUNCE_REQUEST_LEN);
        assert_eq!(&packet[0..8], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&packet[8..12], &be32(ACTION_ANNOUNCE));
        assert_eq!(&packet[12..16], &be32(0x09AB));
        assert_eq!(&packet[16..36], &[0x11; 20], "info hash is raw");
        assert_eq!(&packet[36..56], &[0x22; 20], "peer id is raw");
        assert_eq!(&packet[56..64], &1024u64.to_be_bytes(), "downloaded");
        assert_eq!(&packet[64..72], &4096u64.to_be_bytes(), "left");
        assert_eq!(&packet[72..80], &2048u64.to_be_bytes(), "uploaded");
        assert_eq!(&packet[80..84], &be32(EVENT_STARTED));
        assert_eq!(&packet[84..88], &be32(0), "the IP field is left to the socket");
        assert_eq!(&packet[88..92], &0x2222_2222u32.to_be_bytes(), "key from the peer id");
        assert_eq!(&packet[92..96], &(-1i32).to_be_bytes(), "numwant defaults to -1");
        assert_eq!(&packet[96..98], &6881u16.to_be_bytes());
    }

    #[test]
    fn every_event_has_its_bep_code() {
        assert_eq!(event_code(Event::None), 0);
        assert_eq!(event_code(Event::Completed), 1);
        assert_eq!(event_code(Event::Started), 2);
        assert_eq!(event_code(Event::Stopped), 3);
    }

    #[test]
    fn a_connect_reply_yields_the_connection_id() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_CONNECT));
        packet.extend_from_slice(&be32(0x1234));
        packet.extend_from_slice(&0xDEAD_BEEF_CAFE_F00Du64.to_be_bytes());
        assert_eq!(parse_connect(&packet, 0x1234).unwrap(), 0xDEAD_BEEF_CAFE_F00D);
    }

    #[test]
    fn a_reply_from_another_transaction_is_rejected() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_CONNECT));
        packet.extend_from_slice(&be32(0x1111));
        packet.extend_from_slice(&1u64.to_be_bytes());
        assert!(matches!(
            parse_connect(&packet, 0x2222),
            Err(TrackerError::Malformed(_))
        ));
    }

    #[test]
    fn a_short_reply_is_rejected() {
        assert!(matches!(
            parse_connect(&[0, 0, 0], 0),
            Err(TrackerError::Malformed(_))
        ));
        assert!(matches!(
            parse_connect(&[0u8; 12], 0),
            Err(TrackerError::Malformed(_))
        ));
    }

    #[test]
    fn a_connect_error_is_reported_with_its_message() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_ERROR));
        packet.extend_from_slice(&be32(7));
        packet.extend_from_slice(b"nope\0");
        match parse_connect(&packet, 7) {
            Err(TrackerError::Tracker(message)) => assert_eq!(message, "nope"),
            other => panic!("expected a tracker error, got {other:?}"),
        }
    }

    #[test]
    fn an_announce_reply_yields_interval_counts_and_peers() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_ANNOUNCE));
        packet.extend_from_slice(&be32(0x55));
        packet.extend_from_slice(&be32(900)); // interval
        packet.extend_from_slice(&be32(7)); // leechers
        packet.extend_from_slice(&be32(3)); // seeders
        packet.extend_from_slice(&[203, 0, 113, 5, 0x1A, 0xE1]); // 203.0.113.5:6881
        packet.extend_from_slice(&[198, 51, 100, 9, 0xC8, 0xD5]); // 198.51.100.9:51413
        packet.extend_from_slice(&[10, 0, 0, 1, 0, 0]); // port 0: dropped

        let outcome = parse_announce(&packet, 0x55).unwrap();
        assert_eq!(outcome.peers, vec!["203.0.113.5:6881", "198.51.100.9:51413"]);
        assert_eq!(outcome.interval, 900);
        assert_eq!(outcome.leechers, Some(7));
        assert_eq!(outcome.seeds, Some(3));
        assert!(!outcome.is_failure());
    }

    #[test]
    fn a_refused_announce_becomes_a_failure_outcome() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_ERROR));
        packet.extend_from_slice(&be32(9));
        packet.extend_from_slice(b"torrent not authorised");
        let outcome = parse_announce(&packet, 9).unwrap();
        assert!(outcome.is_failure());
        assert_eq!(outcome.failure.as_deref(), Some("torrent not authorised"));
    }

    #[test]
    fn a_hostile_interval_is_clamped() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_ANNOUNCE));
        packet.extend_from_slice(&be32(1));
        packet.extend_from_slice(&be32(0)); // interval 0
        packet.extend_from_slice(&be32(0));
        packet.extend_from_slice(&be32(0));
        let outcome = parse_announce(&packet, 1).unwrap();
        assert_eq!(outcome.interval, crate::MIN_INTERVAL);
    }

    #[test]
    fn a_scrape_request_carries_the_hashes() {
        let hashes = [[0xAB; 20], [0xCD; 20]];
        let packet = scrape_request(0x99, 0x42, &hashes);
        assert_eq!(packet.len(), 16 + 40);
        assert_eq!(&packet[0..8], &0x99u64.to_be_bytes());
        assert_eq!(&packet[8..12], &be32(ACTION_SCRAPE));
        assert_eq!(&packet[12..16], &be32(0x42));
        assert_eq!(&packet[16..36], &hashes[0]);
        assert_eq!(&packet[36..56], &hashes[1]);
    }

    #[test]
    fn a_scrape_reply_yields_counts_per_hash() {
        let hashes = [[1u8; 20], [2u8; 20]];
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_SCRAPE));
        packet.extend_from_slice(&be32(0x77));
        packet.extend_from_slice(&be32(9)); // seeders
        packet.extend_from_slice(&be32(100)); // completed
        packet.extend_from_slice(&be32(3)); // leechers
        packet.extend_from_slice(&be32(5));
        packet.extend_from_slice(&be32(20));
        packet.extend_from_slice(&be32(1));

        let entries = parse_scrape(&packet, 0x77, &hashes).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seeds, 9);
        assert_eq!(entries[0].downloaded, 100);
        assert_eq!(entries[0].peers, 3);
        assert_eq!(entries[1].seeds, 5);
        assert_eq!(entries[1].peers, 1);
    }

    #[test]
    fn a_scrape_reply_short_of_entries_is_rejected() {
        let hashes = [[1u8; 20], [2u8; 20]];
        let mut packet = Vec::new();
        packet.extend_from_slice(&be32(ACTION_SCRAPE));
        packet.extend_from_slice(&be32(1));
        packet.extend_from_slice(&be32(9));
        packet.extend_from_slice(&be32(100));
        packet.extend_from_slice(&be32(3));
        assert!(matches!(
            parse_scrape(&packet, 1, &hashes),
            Err(TrackerError::Malformed(_))
        ));
    }

    #[test]
    fn an_oversized_scrape_is_refused() {
        let too_many = vec![[0u8; 20]; MAX_SCRAPE_HASHES + 1];
        assert!(matches!(
            scrape("udp://127.0.0.1:1/announce", &too_many),
            Err(TrackerError::Malformed(_))
        ));
    }

    #[test]
    fn only_udp_urls_are_mine() {
        assert!(is_udp_url("udp://tracker.example:1337/announce"));
        assert!(is_udp_url("UDP://tracker.example:1337"));
        assert!(!is_udp_url("http://tracker.example/announce"));
        assert!(!is_udp_url("https://tracker.example/announce"));
        assert!(!is_udp_url("tracker.example:1337"));
    }

    // ---- socket-level behaviour --------------------------------------

    /// A tracker that never answers: the exchange gives up with a timeout.
    #[test]
    fn no_reply_is_a_timeout() {
        let tracker = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(tracker.local_addr().unwrap()).unwrap();
        let started = std::time::Instant::now();
        let result = exchange(
            &client.into(),
            &connect_request(1),
            Duration::from_millis(60),
            2,
        );
        assert!(matches!(result, Err(TrackerError::Timeout)));
        // Two attempts of 60 ms, not the full two-second default.
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// A tracker that drops the first request gets it again.
    #[test]
    fn a_lost_request_is_resent() {
        let tracker = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let tracker_addr = tracker.local_addr().unwrap();
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(tracker_addr).unwrap();

        let responder = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            // Drop the first datagram on the floor, answer the second.
            let _ = tracker.recv_from(&mut buf).unwrap();
            let (_, from) = tracker.recv_from(&mut buf).unwrap();
            let mut reply = Vec::new();
            reply.extend_from_slice(&be32(ACTION_CONNECT));
            reply.extend_from_slice(&buf[12..16]);
            reply.extend_from_slice(&0x1234_5678u64.to_be_bytes());
            tracker.send_to(&reply, from).unwrap();
        });

        let reply = exchange(
            &client.into(),
            &connect_request(0x33),
            Duration::from_millis(200),
            3,
        );
        responder.join().unwrap();
        let connection_id = parse_connect(&reply.unwrap(), 0x33).unwrap();
        assert_eq!(connection_id, 0x1234_5678);
    }
}
