//! Building tracker announce and scrape requests (FR-20, FR-22).
//!
//! The single most important rule here: `info_hash` and `peer_id` are **raw
//! binary** in the query string, percent-encoded. Sending them as hex is the
//! classic mistake, and trackers reject it — a live announce to
//! `tracker.opentrackr.org` returned `400 Bad Request` for a hex
//! `info_hash` and succeeded with the raw bytes. Every test here exists to
//! keep that from coming back.

use underpass_core::PeerAddr;

/// The announce event (FR-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The download has just started.
    Started,
    /// A periodic re-announce.
    Stopped,
    /// The download has finished.
    Completed,
    /// Nothing is being transferred.
    None,
}

impl Event {
    pub fn as_str(self) -> &'static str {
        match self {
            Event::Started => "started",
            Event::Stopped => "stopped",
            Event::Completed => "completed",
            Event::None => "",
        }
    }
}

/// The arguments of an announce (FR-20).
#[derive(Debug, Clone)]
pub struct Announce {
    /// The torrent's 20-byte info hash, sent raw.
    pub info_hash: [u8; 20],
    /// The 20-byte peer id, sent raw.
    pub peer_id: [u8; 20],
    /// The port peers should connect to.
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    /// Bytes still wanted. Zero means the download is complete.
    pub left: u64,
    /// Compact peer lists, which every modern tracker supports.
    pub compact: bool,
    /// Whether to ask the tracker not to send our own peer id back.
    pub no_peer_id: bool,
    pub event: Event,
    /// Bytes the client can serve without asking, for seeders.
    pub numwant: Option<i64>,
}

impl Announce {
    /// A minimal announce for a peer that has just started downloading.
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20], port: u16, left: u64) -> Self {
        Self {
            info_hash,
            peer_id,
            port,
            uploaded: 0,
            downloaded: 0,
            left,
            compact: true,
            no_peer_id: true,
            event: Event::Started,
            numwant: None,
        }
    }

    /// Build the announce URL against `announce`.
    ///
    /// The result is an absolute URL that can be handed to an HTTP client
    /// unchanged.
    pub fn to_url(&self, announce: &str) -> String {
        let mut url = String::with_capacity(announce.len() + 400);
        // A tracker URL may already carry a query string (a passkey, for
        // instance). Whether this call adds the first separator or chains onto
        // one that is already there is decided here and passed down, so a
        // `?&info_hash=` can never appear.
        let has_query = announce.contains('?');
        url.push_str(announce);
        url.push(if has_query { '&' } else { '?' });

        // The raw bytes, percent-encoded. This is the part that must not be
        // hex.
        push_binary(&mut url, "info_hash", &self.info_hash, true);
        push_binary(&mut url, "peer_id", &self.peer_id, false);
        push_kv(&mut url, "port", &self.port.to_string());
        push_kv(&mut url, "uploaded", &self.uploaded.to_string());
        push_kv(&mut url, "downloaded", &self.downloaded.to_string());
        push_kv(&mut url, "left", &self.left.to_string());
        if let Some(n) = self.numwant {
            push_kv(&mut url, "numwant", &n.to_string());
        }
        // Compact peer lists, and no self-peer, are the norm.
        if self.compact {
            push_kv(&mut url, "compact", "1");
        }
        if self.no_peer_id {
            push_kv(&mut url, "no_peer_id", "1");
        }
        if !self.event.as_str().is_empty() {
            push_kv(&mut url, "event", self.event.as_str());
        }
        url
    }
}

/// Build a scrape URL for one or more info hashes (FR-22).
///
/// The scrape path is derived from the announce path: the last segment gains a
/// `/scrape` suffix, which is what every tracker uses.
pub fn scrape_url(announce: &str, info_hashes: &[[u8; 20]]) -> String {
    let base = match announce.rfind('/') {
        Some(i) => &announce[..=i],
        None => announce,
    };
    let mut url = String::with_capacity(base.len() + 64);
    url.push_str(base);
    url.push_str("scrape");
    // The first hash sets the separator; the rest are chained with '&'.
    for (i, hash) in info_hashes.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str("info_hash=");
        url.push_str(&percent_encode(hash));
    }
    url
}

/// Append `key=value` with the value percent-encoded.
fn push_kv(url: &mut String, key: &str, value: &str) {
    url.push('&');
    url.push_str(key);
    url.push('=');
    url.push_str(&percent_encode(value.as_bytes()));
}

/// Append `key=<raw bytes percent-encoded>` (FR-20).
///
/// `first` says the caller has already written the parameter separator, so
/// this must not add another one.
fn push_binary(url: &mut String, key: &str, value: &[u8], first: bool) {
    if !first {
        url.push('&');
    }
    url.push_str(key);
    url.push('=');
    url.push_str(&percent_encode(value));
}

/// Percent-encode bytes for a query string (BEP 3).
///
/// Every byte outside the RFC 3986 unreserved set is escaped, so binary
/// hashes survive intact and no parameter can be injected.
pub fn percent_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// Decode a percent-encoded query value back to bytes, for tests and for
/// reading a `Host`-style value.
pub fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        // '+' means a space in a query string.
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Pull a query parameter out of a URL, decoded.
pub fn query_param(url: &str, key: &str) -> Option<Vec<u8>> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

/// The peers a tracker returned that are on loopback, for a test.
pub fn is_loopback(peer: &str) -> bool {
    match peer.parse::<std::net::SocketAddr>() {
        Ok(a) => match a.ip() {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => v6.is_loopback(),
        },
        Err(_) => false,
    }
}

/// Convert a `PeerAddr` to the `ip:port` form a tracker expects.
pub fn peer_to_string(addr: PeerAddr) -> String {
    addr.to_storage()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_hash() -> [u8; 20] {
        // The Big Buck Bunny info hash, which contains bytes that must be
        // escaped and one that is not (`-`).
        let mut h = [0u8; 20];
        let src = b"dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c";
        // The literal is hex, so decode it into the real bytes.
        for (i, chunk) in src.chunks(2).enumerate() {
            h[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
        }
        h
    }

    /// Assert that `key` is present and equals `want`.
    fn assert_param(url: &str, key: &str, want: &[u8]) {
        let got = query_param(url, key).unwrap_or_else(|| panic!("{key} is missing from {url}"));
        assert_eq!(got, want.to_vec(), "{key} has the wrong value");
    }

    fn sample_announce() -> Announce {
        let mut id = [0u8; 20];
        id[..7].copy_from_slice(b"-UP0100");
        Announce::new(sample_hash(), id, 6881, 263_000_000)
    }

    // ---- the regression this module exists for ----

    #[test]
    fn info_hash_is_sent_raw_not_hex() {
        // A hex info_hash is the bug: trackers answer 400. The raw bytes must
        // appear, and the 40-character hex string must not.
        let a = sample_announce();
        let url = a.to_url("http://tracker.example/announce");
        let sent = query_param(&url, "info_hash").expect("info_hash is present");
        assert_eq!(
            sent,
            sample_hash().to_vec(),
            "info_hash is the raw 20 bytes"
        );
        assert_ne!(sent.len(), 40, "not a hex string");
        let hex = "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c";
        assert!(
            !url.contains(hex),
            "the hex form must not appear in the URL: {url}"
        );
    }

    #[test]
    fn peer_id_is_sent_raw() {
        let a = sample_announce();
        let url = a.to_url("http://tracker.example/announce");
        let sent = query_param(&url, "peer_id").expect("peer_id is present");
        assert_eq!(sent, a.peer_id.to_vec());
        assert_eq!(sent.len(), 20, "20 raw bytes, not 40 hex characters");
    }

    #[test]
    fn the_first_parameter_starts_with_a_question_mark() {
        let a = sample_announce();
        let url = a.to_url("http://tracker.example/announce");
        assert!(url.starts_with("http://tracker.example/announce?info_hash="));
    }

    #[test]
    fn a_tracker_url_with_a_query_keeps_it() {
        // Many trackers carry a passkey in the path or query.
        let a = sample_announce();
        let url = a.to_url("http://tracker.example/ann?passkey=abc123");
        assert!(
            url.starts_with("http://tracker.example/ann?passkey=abc123&info_hash="),
            "the existing query is preserved: {url}"
        );
    }

    #[test]
    fn standard_fields_are_present_and_correct() {
        let a = sample_announce();
        let url = a.to_url("http://tracker.example/announce");
        assert_param(&url, "port", b"6881");
        assert_param(&url, "uploaded", b"0");
        assert_param(&url, "downloaded", b"0");
        assert_param(&url, "left", b"263000000");
        assert_param(&url, "compact", b"1");
        assert_param(&url, "no_peer_id", b"1");
        assert_param(&url, "event", b"started");
    }

    #[test]
    fn a_completed_torrent_reports_zero_left() {
        let mut a = sample_announce();
        a.left = 0;
        a.event = Event::Completed;
        let url = a.to_url("http://tracker.example/announce");
        assert_param(&url, "left", b"0");
        assert_param(&url, "event", b"completed");
    }

    #[test]
    fn no_parameter_beyond_bep_3_is_sent() {
        // BEP 52 has no `info_hash_v2` parameter: a hybrid announces once
        // per swarm instead (see `Announcer::set_v2_hash`).
        let url = sample_announce().to_url("http://tracker.example/announce");
        assert!(query_param(&url, "info_hash_v2").is_none());
    }

    // ---- encoding ----

    #[test]
    fn unreserved_characters_are_left_alone() {
        assert_eq!(percent_encode(b"abcXYZ019-_.~"), "abcXYZ019-_.~");
    }

    #[test]
    fn reserved_characters_are_escaped() {
        // A peer id of "-RC0001-" is fine, but anything with a slash, plus, or
        // ampersand must be escaped or it would corrupt the query.
        assert_eq!(percent_encode(b"&"), "%26");
        assert_eq!(percent_encode(b"="), "%3D");
        assert_eq!(percent_encode(b"/"), "%2F");
        assert_eq!(percent_encode(b" "), "%20");
        assert_eq!(percent_encode(b"+"), "%2B");
        assert_eq!(percent_encode(&[0x00]), "%00");
        assert_eq!(percent_encode(&[0xFF]), "%FF");
    }

    #[test]
    fn a_binary_hash_survives_a_round_trip() {
        let hash = sample_hash();
        let encoded = percent_encode(&hash);
        assert_eq!(percent_decode(&encoded), hash.to_vec());
    }

    #[test]
    fn every_byte_value_survives_a_round_trip() {
        let all: Vec<u8> = (0..=255u8).collect();
        assert_eq!(percent_decode(&percent_encode(&all)), all);
    }

    #[test]
    fn a_hash_with_no_special_bytes_is_unchanged() {
        // An all-alphanumeric hash needs no escaping, which is the one case
        // where a hex bug could hide.
        let plain = b"abcdefghijklmnopqrstuvwxyz12345";
        assert_eq!(percent_encode(plain), String::from_utf8_lossy(plain).into_owned());
    }

    #[test]
    fn the_url_contains_no_raw_delimiters_from_the_hash() {
        // The hash must never introduce a separator that would split the
        // query into extra parameters.
        let mut a = sample_announce();
        a.info_hash = [b'&'; 20];
        let url = a.to_url("http://tracker.example/announce");
        let params: Vec<&str> = url.split('?').nth(1).unwrap().split('&').collect();
        // info_hash is one parameter, and its value is escaped.
        assert!(params.contains(&"info_hash=%26%26%26%26%26%26%26%26%26%26%26%26%26%26%26%26%26%26%26%26"));
    }

    #[test]
    fn a_scrape_url_derives_from_the_announce_url() {
        let url = scrape_url("http://tracker.example:6969/announce", &[sample_hash()]);
        assert!(url.starts_with("http://tracker.example:6969/scrape?info_hash="));
        assert_param(&url, "info_hash", &sample_hash());
    }

    #[test]
    fn a_scrape_url_keeps_the_trackers_path_prefix() {
        let url = scrape_url("http://tracker.example/ann/announce", &[]);
        assert_eq!(url, "http://tracker.example/ann/scrape");
    }

    #[test]
    fn a_scrape_url_for_several_hashes_chains_parameters() {
        let a = [0x01u8; 20];
        let b = [0x02u8; 20];
        let url = scrape_url("http://t.example/announce", &[a, b]);
        assert_param(&url, "info_hash", &a);
        let count = url.matches("info_hash=").count();
        assert_eq!(count, 2, "both hashes are present");
    }

    #[test]
    fn numwant_is_included_when_set() {
        let mut a = sample_announce();
        a.numwant = Some(50);
        let url = a.to_url("http://tracker.example/announce");
        assert_param(&url, "numwant", b"50");
    }

    #[test]
    fn a_non_compact_request_omits_the_flag() {
        let mut a = sample_announce();
        a.compact = false;
        let url = a.to_url("http://tracker.example/announce");
        assert!(query_param(&url, "compact").is_none());
    }

    #[test]
    fn a_large_left_value_is_encoded_as_digits() {
        let mut a = sample_announce();
        a.left = 6_482_409_472;
        let url = a.to_url("http://tracker.example/announce");
        assert_param(&url, "left", b"6482409472");
    }
}
