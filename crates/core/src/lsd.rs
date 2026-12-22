//! Local Service Discovery (BEP 14), the LAN announce a client sends so nearby
//! peers can find each other without a tracker or DHT (FR-19).
//!
//! An announce is an HTTP-shaped request over UDP multicast, which is why the
//! spec defines it in terms of `Host` and friends rather than a binary format:
//!
//! ```text
//! BT-SEARCH * HTTP/1.1\r\n
//! Host: 239.192.152.143:6771\r\n
//! Port: 6881\r\n
//! Infohash: <40 hex chars>\r\n
//! cookie: <opaque>\r\n
//! \r\n
//! \r\n
//! ```
//!
//! Two properties of the format drive the design here:
//!
//! - **The sending port is in the payload, but the reachable address is the UDP
//!   source.** A client cannot trust the `Port` header, and a peer that
//!   announces a private address is behind NAT. BEP 14 settles this by taking
//!   the peer id from the packet source, so [`Announce::reachable_port`] is only
//!   ever used after that substitution.
//! - **Any unknown header must be ignored** (BEP 14, "As with any HTTP request
//!   to ensure forwards-compatibility"). A client that rejects an announce for
//!   carrying a header it does not recognise would silently miss every peer
//!   running a newer version.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

/// The org-local multicast group (BEP 14 group A).
pub const GROUP_V4: Ipv4Addr = Ipv4Addr::new(239, 192, 152, 143);
/// The site-local multicast group (BEP 14 group B).
pub const GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff15, 0, 0, 0, 0, 0, 0xefc0, 0x988f);
/// The port both groups use (BEP 14).
pub const PORT: u16 = 6771;

/// How often a client re-announces (BEP 14, "Usage").
///
/// The spec says every 5 minutes per listening interface, and separately warns a
/// client to send no more than one announce per minute to avoid a multicast
/// storm on a large network. The floor is the binding constraint, so it is used.
pub const ANNOUNCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The largest announce accepted (BEP 14: keep packets under 1400 bytes).
///
/// A datagram is only refused beyond this; a shorter announce carrying several
/// infohashes is legitimate.
pub const MAX_ANNOUNCE_BYTES: usize = 1400;

/// A parsed announce: the infohashes a peer is participating in, and the port it
/// claims to listen on.
///
/// The claiming client's address is deliberately absent: it comes from the UDP
/// source of the packet, which is the only part BEP 14 trusts (FR-25, FR-26).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    /// One entry per `Infohash` header, in the order they appeared. BEP 14
    /// allows several consecutive ones so a client with many torrents announces
    /// them together.
    pub infohashes: Vec<[u8; 20]>,
    /// The `Port` header. This is what the sender *claims*; see the module note.
    pub port: u16,
    /// The `cookie` header when present, so a client can recognise its own
    /// announce coming back through multicast loopback and ignore it.
    pub cookie: Option<Vec<u8>>,
}

impl Announce {
    /// True when this is the same client seeing its own announce reflected back.
    pub fn is_own_echo(&self, cookie: &[u8]) -> bool {
        self.cookie.as_deref() == Some(cookie) && !cookie.is_empty()
    }

    /// The port this peer is actually reachable on.
    ///
    /// BEP 14 resolves this from the packet source rather than the header, so
    /// the only trustworthy "port" is the one the datagram came *from*. A
    /// multicast sender's source port is ephemeral, which is why this takes the
    /// observation explicitly.
    pub fn reachable_port(source_port: u16) -> u16 {
        source_port
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LsdError {
    #[error("the announce is {0} bytes, above the {1} byte limit")]
    TooLarge(usize, usize),
    #[error("the announce does not start with BT-SEARCH")]
    NotAnAnnounce,
    #[error("the announce has no Infohash header")]
    NoInfohash,
    #[error("Infohash {0:?} is not 40 hex characters")]
    BadInfohash(String),
    #[error("the announce has no Port header")]
    NoPort,
    #[error("Port {0:?} is not a number in 1..=65535")]
    BadPort(String),
}

/// Parse an announce.
///
/// Header names are matched case-insensitively, as HTTP requires (BEP 14 calls
/// the format HTTP over multicast). Unknown headers are ignored, which is what
/// keeps a peer running a newer implementation discoverable.
pub fn decode(payload: &[u8]) -> Result<Announce, LsdError> {
    if payload.len() > MAX_ANNOUNCE_BYTES {
        return Err(LsdError::TooLarge(payload.len(), MAX_ANNOUNCE_BYTES));
    }
    let text = std::str::from_utf8(payload)
        .map_err(|_| LsdError::NotAnAnnounce)?;

    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    // "BT-SEARCH * HTTP/1.1". The method is what identifies an announce, so a
    // packet without it is ignored rather than parsed as one.
    if !request_line
        .split_whitespace()
        .next()
        .is_some_and(|m| m.eq_ignore_ascii_case("BT-SEARCH"))
    {
        return Err(LsdError::NotAnAnnounce);
    }

    let mut infohashes = Vec::new();
    let mut port = None;
    let mut cookie = None;

    for line in lines {
        if line.is_empty() {
            // The blank line ends the headers; BEP 14 sends a second CRLF, and
            // anything after it is not a header.
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            // A header line without a colon is malformed, but per BEP 14 an
            // unparsable line is skipped rather than failing the whole announce:
            // one bad header must not cost us the peers in the others.
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("Infohash") {
            match parse_infohash(value) {
                Ok(h) => infohashes.push(h),
                // One malformed infohash does not invalidate the others, so the
                // bad one is dropped and parsing continues. If that leaves none,
                // the caller still sees an error below.
                Err(_) => continue,
            }
        } else if name.eq_ignore_ascii_case("Port") {
            match value.parse::<u16>() {
                Ok(p) if p != 0 => port = Some(p),
                _ => continue,
            }
        } else if name.eq_ignore_ascii_case("cookie") {
            cookie = Some(value.as_bytes().to_vec());
        }
        // Every other header is ignored on purpose (BEP 14).
    }

    if infohashes.is_empty() {
        return Err(LsdError::NoInfohash);
    }
    let Some(port) = port else {
        return Err(LsdError::NoPort);
    };
    Ok(Announce {
        infohashes,
        port,
        cookie,
    })
}

/// Build an announce for one infohash.
///
/// Returns `None` if it would exceed the MTU-safe limit, which a single
/// infohash cannot do; the `Option` exists so both encoders share one signature.
pub fn encode(infohash: &[u8; 20], port: u16, cookie: &[u8]) -> Option<Vec<u8>> {
    encode_many(&[*infohash], port, cookie)
}

/// Build one announce carrying several infohashes.
///
/// BEP 14 allows consecutive `Infohash` headers so a client with more than a
/// handful of active torrents does not need a separate packet per torrent.
/// Returns `None` when the result would exceed the MTU-safe limit, because a
/// fragmented datagram is worse than no announce at all.
pub fn encode_many(infohashes: &[[u8; 20]], port: u16, cookie: &[u8]) -> Option<Vec<u8>> {
    if infohashes.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(96 + infohashes.len() * 48);
    out.extend_from_slice(b"BT-SEARCH * HTTP/1.1\r\n");
    // The Host header names the group the announce is sent to (BEP 14).
    out.extend_from_slice(format!("Host: {GROUP_V4}:{PORT}\r\n").as_bytes());
    out.extend_from_slice(format!("Port: {port}\r\n").as_bytes());
    for h in infohashes {
        out.extend_from_slice(b"Infohash: ");
        out.extend_from_slice(hex(h).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !cookie.is_empty() {
        out.extend_from_slice(b"cookie: ");
        out.extend_from_slice(cookie);
        out.extend_from_slice(b"\r\n");
    }
    // BEP 14's example ends with two CRLF: one to close the headers, one blank
    // line after them.
    out.extend_from_slice(b"\r\n\r\n");
    if out.len() > MAX_ANNOUNCE_BYTES {
        return None;
    }
    Some(out)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Decode a 40-character hex infohash (BEP 14: "hex-encoded infohash").
fn parse_infohash(text: &str) -> Result<[u8; 20], LsdError> {
    if text.len() != 40 {
        return Err(LsdError::BadInfohash(text.to_string()));
    }
    let bytes = text.as_bytes();
    let mut out = [0u8; 20];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_digit(bytes[i * 2]).ok_or_else(|| LsdError::BadInfohash(text.to_string()))?;
        let lo = hex_digit(bytes[i * 2 + 1]).ok_or_else(|| LsdError::BadInfohash(text.to_string()))?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

/// Accept either case: peers differ on whether they send an upper or lower hex
/// infohash, and both are common in the wild.
fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// The `Host` header value BEP 14 specifies for a group.
pub fn host_header(group_v6: bool) -> String {
    if group_v6 {
        format!("[{GROUP_V6}]:{PORT}")
    } else {
        format!("{GROUP_V4}:{PORT}")
    }
}

impl fmt::Display for Announce {
    /// Renders without peer addresses or torrent names, so an announce can be
    /// logged at INFO without violating NFR-35.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} infohash(es), port {}",
            self.infohashes.len(),
            self.port
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH_A: [u8; 20] = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
        0xcd, 0xef, 0x01, 0x23, 0x45, 0x67,
    ];

    fn sample() -> Vec<u8> {
        let a = hex(&HASH_A);
        format!(
            "BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: 6881\r\nInfohash: {a}\r\n\r\n\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn a_bep14_announce_round_trips() {
        let raw = sample();
        let msg = decode(&raw).expect("a well-formed announce parses");
        assert_eq!(msg.infohashes, vec![HASH_A]);
        assert_eq!(msg.port, 6881);
        assert!(msg.cookie.is_none());
    }

    #[test]
    fn encode_then_decode_round_trips() {
        let raw = encode(&HASH_A, 51413, b"cookie").expect("fits");
        let msg = decode(&raw).expect("our own announce parses");
        assert_eq!(msg.infohashes, vec![HASH_A]);
        assert_eq!(msg.port, 51413);
        assert_eq!(msg.cookie.as_deref(), Some(&b"cookie"[..]));
        // The method and Host header are what BEP 14 identifies the packet by.
        assert!(raw.starts_with(b"BT-SEARCH * HTTP/1.1\r\n"));
        // BEP 14 ends the headers with a blank line, i.e. the final CRLF has an
        // empty line before it rather than a doubled CRLF.
        assert!(
            raw.ends_with(b"\r\n\r\n"),
            "the announce ends with a blank line"
        );
    }

    #[test]
    fn several_infohashes_share_one_announce() {
        // BEP 14: a client with more than five torrents may announce them
        // together rather than round-robin.
        let b = [0xAAu8; 20];
        let raw = encode_many(&[HASH_A, b], 6881, b"").expect("fits");
        let msg = decode(&raw).expect("parses");
        assert_eq!(msg.infohashes, vec![HASH_A, b]);
        assert!(
            raw.len() <= MAX_ANNOUNCE_BYTES,
            "a multi-torrent announce stays under the MTU limit"
        );
    }

    #[test]
    fn an_announce_too_large_to_fragment_is_refused() {
        // BEP 14 warns that packets over 1400 bytes fragment. Refusing is
        // better than emitting a datagram that may never arrive whole.
        let many: Vec<[u8; 20]> = (0..40).map(|i| [i as u8; 20]).collect();
        assert!(encode_many(&many, 6881, b"").is_none(), "refused, not truncated");
    }

    #[test]
    fn an_empty_infohash_list_encodes_to_nothing() {
        assert!(encode_many(&[], 6881, b"").is_none());
    }

    #[test]
    fn an_oversized_datagram_is_refused_before_parsing() {
        // NFR-26 / AC-21: a peer cannot make us allocate with a length claim.
        let big = vec![b'A'; MAX_ANNOUNCE_BYTES + 1];
        assert!(matches!(
            decode(&big),
            Err(LsdError::TooLarge(_, _))
        ));
        // One byte under the limit is a parse failure, not a size refusal.
        let just_under = vec![b'A'; MAX_ANNOUNCE_BYTES];
        assert!(!matches!(decode(&just_under), Err(LsdError::TooLarge(..))));
    }

    #[test]
    fn a_packet_that_is_not_an_announce_is_rejected() {
        // The method is what identifies an announce, so anything else on the
        // group is ignored rather than parsed.
        assert!(matches!(
            decode(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"),
            Err(LsdError::NotAnAnnounce)
        ));
        assert!(matches!(decode(b""), Err(LsdError::NotAnAnnounce)));
        // Non-UTF-8 is not an announce either.
        assert!(decode(&[0xFF, 0xFE, 0x00]).is_err());
    }

    #[test]
    fn an_announce_without_an_infohash_is_rejected() {
        let raw = b"BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: 6881\r\n\r\n\r\n";
        assert!(matches!(decode(raw), Err(LsdError::NoInfohash)));
    }

    #[test]
    fn an_announce_without_a_port_is_rejected() {
        let a = hex(&HASH_A);
        let raw = format!("BT-SEARCH * HTTP/1.1\r\nInfohash: {a}\r\n\r\n\r\n");
        assert!(matches!(decode(raw.as_bytes()), Err(LsdError::NoPort)));
    }

    #[test]
    fn a_zero_port_is_not_a_peer() {
        // Port 0 is not something to dial, so it is refused rather than queued.
        let a = hex(&HASH_A);
        let raw = format!("BT-SEARCH * HTTP/1.1\r\nPort: 0\r\nInfohash: {a}\r\n\r\n\r\n");
        assert!(matches!(decode(raw.as_bytes()), Err(LsdError::NoPort)));
    }

    #[test]
    fn a_malformed_infohash_is_dropped_but_the_rest_survive() {
        // One bad infohash in a multi-hash announce must not cost us the others.
        let a = hex(&HASH_A);
        let raw = format!(
            "BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: zzzz\r\nInfohash: {a}\r\n\r\n\r\n"
        );
        let msg = decode(raw.as_bytes()).expect("the good hash survives");
        assert_eq!(msg.infohashes, vec![HASH_A]);
    }

    #[test]
    fn an_infohash_of_the_wrong_length_is_rejected() {
        for bad in ["abcd", &"f".repeat(39), &"f".repeat(41)] {
            let raw = format!("BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: {bad}\r\n\r\n\r\n");
            assert!(
                decode(raw.as_bytes()).is_err(),
                "a {}-character infohash is not valid",
                bad.len()
            );
        }
    }

    #[test]
    fn either_hex_case_is_accepted() {
        // Peers differ on upper and lower case, and the wire carries both.
        let upper = hex(&HASH_A).to_uppercase();
        let lower = hex(&HASH_A);
        for text in [upper, lower] {
            let raw = format!("BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: {text}\r\n\r\n\r\n");
            assert_eq!(
                decode(raw.as_bytes()).expect("parses").infohashes,
                vec![HASH_A],
                "{text} decodes to the same hash"
            );
        }
    }

    #[test]
    fn unknown_headers_are_ignored() {
        // BEP 14 requires forwards compatibility: a newer peer's extra headers
        // must not make us drop an otherwise valid announce.
        let a = hex(&HASH_A);
        let raw = format!(
            "BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: {a}\r\nX-Future-Thing: yes\r\nNodeID: abc\r\n\r\n\r\n"
        );
        let msg = decode(raw.as_bytes()).expect("unknown headers do not break it");
        assert_eq!(msg.infohashes, vec![HASH_A]);
        assert_eq!(msg.port, 6881);
    }

    #[test]
    fn header_names_are_case_insensitive() {
        // The format is HTTP over multicast, so case must not matter.
        let a = hex(&HASH_A);
        let raw = format!("bt-search * HTTP/1.1\r\nport: 6881\r\ninfohash: {a}\r\n\r\n\r\n");
        let msg = decode(raw.as_bytes()).expect("lower case parses");
        assert_eq!(msg.infohashes, vec![HASH_A]);
        assert_eq!(msg.port, 6881);
    }

    #[test]
    fn a_malformed_header_line_does_not_discard_the_announce() {
        let a = hex(&HASH_A);
        let raw = format!(
            "BT-SEARCH * HTTP/1.1\r\nthis line has no colon\r\nPort: 6881\r\nInfohash: {a}\r\n\r\n\r\n"
        );
        let msg = decode(raw.as_bytes()).expect("the good headers survive");
        assert_eq!(msg.infohashes, vec![HASH_A]);
    }

    #[test]
    fn content_after_the_blank_line_is_not_a_header() {
        // BEP 14 sends two CRLFs; anything after them is the body, not headers.
        let a = hex(&HASH_A);
        let raw = format!(
            "BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: {a}\r\n\r\n\r\nPort: 1234\r\n"
        );
        let msg = decode(raw.as_bytes()).expect("parses");
        assert_eq!(msg.port, 6881, "the body cannot change the port");
    }

    #[test]
    fn a_cookie_identifies_our_own_echo() {
        // A client filters its own announce out of multicast loopback by cookie.
        let raw = encode(&HASH_A, 6881, b"abcd1234").unwrap();
        let msg = decode(&raw).unwrap();
        assert!(msg.is_own_echo(b"abcd1234"), "our own cookie matches");
        assert!(!msg.is_own_echo(b"something-else"));
        // An announce with no cookie is never treated as an echo.
        let bare = encode(&HASH_A, 6881, b"").unwrap();
        assert!(!decode(&bare).unwrap().is_own_echo(b""));
    }

    #[test]
    fn the_reachable_port_comes_from_the_packet_source() {
        // BEP 14: the address is the UDP source, so the announced port header
        // is only a hint. A multicast sender's source port is what we dial.
        assert_eq!(Announce::reachable_port(54321), 54321);
    }

    #[test]
    fn display_carries_no_addresses_or_names() {
        // NFR-35: an announce may be logged at INFO, so its rendering must not
        // leak a peer address or a torrent name.
        let msg = Announce {
            infohashes: vec![HASH_A],
            port: 6881,
            cookie: None,
        };
        let rendered = msg.to_string();
        assert!(rendered.contains("1 infohash"), "{rendered}");
        assert!(!rendered.contains('.'), "no address in {rendered}");
    }

    #[test]
    fn the_group_addresses_match_bep14() {
        assert_eq!(GROUP_V4.to_string(), "239.192.152.143");
        assert_eq!(GROUP_V6.to_string(), "ff15::efc0:988f");
        assert_eq!(PORT, 6771);
        assert_eq!(host_header(false), "239.192.152.143:6771");
        assert_eq!(host_header(true), "[ff15::efc0:988f]:6771");
    }
}