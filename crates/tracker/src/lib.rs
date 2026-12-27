//! Tracker support: HTTP/HTTPS and UDP announce and scrape (FR-20, FR-22,
//! NFR-20).
//!
//! A hand-written HTTP/1.1 client is used instead of a general-purpose one.
//! Tracker responses are small, single-request documents; a full HTTP stack
//! would add connection-pool state and header machinery that the memory
//! budget cannot afford (C-2, NFR-1). Only what a tracker actually needs is
//! implemented: one request, one response, redirect following, and gzip. UDP
//! trackers are spoken with their own binary protocol ([`udp`], BEP 15).
//!
//! The module split is:
//! - [`announce`] — builds announce and scrape URLs, where the raw-binary
//!   encoding of `info_hash` matters.
//! - [`http`] — the HTTP/1.1 request/response path.
//! - [`udp`] — the BEP 15 packet codec and the socket exchange.
//! - [`protocol`] — decoding bencode responses and scheduling re-announces.
//!
//! `info_hash` and `peer_id` go into the query string as **raw percent-encoded
//! bytes**. A hex `info_hash` is rejected by real trackers with `400 Bad
//! Request`, which is what the tests in `announce` exist to prevent.
#![forbid(unsafe_code)]

pub mod announcer;
pub mod announce;
pub mod http;
pub mod udp;

use underpass_core::bencode;
use std::collections::BTreeMap;
use std::time::Duration;

pub use announcer::{AnnounceCounters, Announcer, Outcome, StopAnnounce, STOP_TIMEOUT};
pub use http::{get as http_get, Response as HttpResponse, TrackerError};
pub use announce::{
    percent_decode, percent_encode, query_param, scrape_url, Announce, Event,
};

/// Largest response accepted from a tracker (NFR-25). A real announce
/// response with hundreds of peers is a few KiB.
pub const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// Default announce interval when a tracker does not state one (NFR-20).
pub const DEFAULT_INTERVAL: u64 = 1800;
/// Lower bound on the interval, so a hostile tracker cannot force a re-announce
/// storm.
pub const MIN_INTERVAL: u64 = 60;

/// The result of one announce.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnnounceResult {
    /// Peers from the compact `peers` field, as `ip:port` strings.
    pub peers: Vec<String>,
    /// Peers from `peers6`, for IPv6.
    pub peers6: Vec<String>,
    /// Peers with a BEP 41 id prefix, resolved against the torrent's peers.
    pub peer_ids: Vec<String>,
    /// The tracker's minimum re-announce interval.
    pub interval: u64,
    /// How many seeders the tracker reports.
    pub seeds: Option<i64>,
    /// How many leechers the tracker reports.
    pub peers_count: Option<i64>,
    /// The tracker's reason, e.g. a maintenance notice.
    pub warning: Option<String>,
    /// A failure message from the tracker, e.g. an unknown info hash.
    pub failure: Option<String>,
}

impl AnnounceResult {
    pub fn is_failure(&self) -> bool {
        self.failure.is_some()
    }

    /// Every peer address, v4 and v6, for the engine's peer table.
    pub fn all_peers(&self) -> Vec<String> {
        let mut out = self.peers.clone();
        out.extend(self.peers6.iter().cloned());
        out
    }
}

/// The result of a scrape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScrapeResult {
    pub seeds: i64,
    pub peers: i64,
    pub downloaded: i64,
}

/// One announce URL with its scheduling state.
#[derive(Debug, Clone)]
pub struct TrackerEntry {
    pub url: String,
    /// The tier this tracker belongs to; lower tiers are tried first.
    pub tier: usize,
    /// When the next announce is due, as a monotonic offset in seconds.
    pub next_announce: u64,
    /// The interval the tracker last reported.
    pub interval: u64,
    /// Consecutive failures, used to back off.
    pub failures: u32,
    /// True once this tracker has answered since the torrent last started,
    /// so it holds our address and needs a `stopped` when we go (BEP 3).
    pub answered: bool,
    /// Result of the last announce, independent of whether a stop is due.
    pub status: TrackerStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerStatus {
    Waiting,
    Working,
    Warning,
    Rejected,
    Failed,
}

impl TrackerEntry {
    pub fn new(url: String, tier: usize) -> Self {
        Self {
            url,
            tier,
            next_announce: 0,
            interval: DEFAULT_INTERVAL,
            failures: 0,
            answered: false,
            status: TrackerStatus::Waiting,
        }
    }
}

/// Schedule announces across a torrent's trackers (NFR-20).
///
/// A jittered timer is used so many torrents do not announce in lockstep. The
/// interval is never shorter than the tracker's stated `min interval` or
/// `MIN_INTERVAL`, whichever is larger.
pub struct AnnounceScheduler {
    entries: Vec<TrackerEntry>,
    /// Deterministic jitter source, seeded from the clock.
    jitter: u64,
}

impl AnnounceScheduler {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            jitter: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1)
            | 1,
        }
    }

    /// Build a scheduler from a torrent's announce URL and tiers.
    pub fn from_torrent(t: &underpass_core::torrent::Torrent) -> Self {
        let mut s = Self::new();
        if let Some(ref url) = t.announce {
            s.add(url.clone(), 0);
        }
        for (tier, urls) in t.announce_list.iter().enumerate() {
            for url in urls {
                s.add(url.clone(), tier + 1);
            }
        }
        s
    }

    pub fn add(&mut self, url: String, tier: usize) {
        if url.is_empty() || self.entries.iter().any(|e| e.url == url) {
            return;
        }
        self.entries.push(TrackerEntry::new(url, tier));
    }

    pub fn entries(&self) -> &[TrackerEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn next_random(&mut self) -> u64 {
        // xorshift64: enough spread for jitter, no dependency.
        self.jitter ^= self.jitter << 13;
        self.jitter ^= self.jitter >> 7;
        self.jitter ^= self.jitter << 17;
        self.jitter
    }

    /// Trackers due for an announce at time `now` (seconds), lowest tier first.
    pub fn due(&self, now: u64) -> Vec<String> {
        let mut due: Vec<&TrackerEntry> = self
            .entries
            .iter()
            .filter(|e| e.next_announce <= now)
            .collect();
        // Lower tiers are tried first, so a working primary tracker is used
        // before falling back.
        due.sort_by_key(|e| (e.tier, e.url.clone()));
        due.into_iter().map(|e| e.url.clone()).collect()
    }

    /// Record a successful announce and schedule the next one.
    pub fn on_success(&mut self, url: &str, reported_interval: u64) {
        self.on_reply(url, reported_interval, TrackerStatus::Working);
    }

    fn on_reply(&mut self, url: &str, reported_interval: u64, status: TrackerStatus) {
        let interval = reported_interval.clamp(MIN_INTERVAL, 24 * 3600);
        // Jitter by up to 10% so trackers do not see a thundering herd.
        let spread = interval / 10;
        let jitter = if spread == 0 { 0 } else { self.next_random() % spread };
        if let Some(e) = self.entries.iter_mut().find(|e| e.url == url) {
            e.interval = interval;
            e.failures = 0;
            e.answered = true;
            e.status = status;
            e.next_announce = e.next_announce + interval + jitter;
        }
    }

    /// Take back every tracker that answered, for a `stopped` announce, and
    /// make each due again at `now` so a restart announces `started` at once.
    ///
    /// Trackers that never answered keep their backoff: they hold nothing to
    /// withdraw, and a restart should not hammer one that is down.
    pub fn take_answered(&mut self, now: u64) -> Vec<String> {
        let mut urls = Vec::new();
        for e in self.entries.iter_mut().filter(|e| e.answered) {
            e.answered = false;
            e.next_announce = now;
            urls.push(e.url.clone());
        }
        urls
    }

    /// Replace the trackers, returning the ones taken away that hold our
    /// address and so need a `stopped`.
    ///
    /// A tracker in both lists keeps its schedule, so an edit is no reason
    /// to announce to it before its interval is up (NFR-20). A new one is
    /// due at `now`.
    pub fn replace(&mut self, trackers: Vec<(String, usize)>, now: u64) -> Vec<String> {
        let mut old = std::mem::take(&mut self.entries);
        for (url, tier) in trackers {
            match old.iter().position(|e| e.url == url) {
                Some(at) => self.entries.push(TrackerEntry { tier, ..old.swap_remove(at) }),
                None => {
                    let count = self.entries.len();
                    self.add(url, tier);
                    if let Some(added) = self.entries.get_mut(count) {
                        added.next_announce = now;
                    }
                }
            }
        }
        old.into_iter().filter(|e| e.answered).map(|e| e.url).collect()
    }

    /// Record a failed announce and back off exponentially (FR-20).
    pub fn on_failure(&mut self, url: &str, now: u64) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.url == url) {
            e.failures = e.failures.saturating_add(1);
            e.status = TrackerStatus::Failed;
            // Back off up to an hour, doubling with each failure.
            let backoff = MIN_INTERVAL
                .saturating_mul(1u64 << e.failures.min(6))
                .min(3600);
            e.next_announce = now + backoff;
        }
    }
}

impl Default for AnnounceScheduler {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse an announce response body.
pub fn parse_announce(body: &[u8]) -> Result<AnnounceResult, String> {
    let dict = bencode::decode_dict(body).map_err(|e| format!("bad announce response: {e}"))?;
    let mut out = AnnounceResult::default();

    if let Some(failure) = dict.bytes("failure reason") {
        out.failure = Some(String::from_utf8_lossy(failure).into_owned());
        return Ok(out);
    }
    if let Some(warning) = dict.bytes("warning message") {
        out.warning = Some(String::from_utf8_lossy(warning).into_owned());
    }
    out.interval = dict
        .int("interval")
        .map(|v| (v as u64).clamp(MIN_INTERVAL, 24 * 3600))
        .unwrap_or(DEFAULT_INTERVAL);

    if let Some(seeds) = dict.int("complete") {
        out.seeds = Some(seeds);
    }
    if let Some(peers) = dict.int("incomplete") {
        out.peers_count = Some(peers);
    }

    // Compact peers: 6 bytes each, 4 for the address and 2 for the port.
    if let Some(raw) = dict.bytes("peers") {
        out.peers = parse_compact_v4(raw);
    }
    // IPv6 peers: 18 bytes each.
    if let Some(raw) = dict.bytes("peers6") {
        out.peers6 = parse_compact_v6(raw);
    }
    // BEP 41: peers given as id prefixes, expanded by the caller.
    if let Some(entries) = dict.list("peers") {
        for e in entries {
            if let bencode::Value::Dict(d) = e {
                if let Some(id) = d.bytes("peer id") {
                    out.peer_ids.push(String::from_utf8_lossy(id).into_owned());
                }
            }
        }
    }
    Ok(out)
}

/// Decode the compact IPv4 peer list: 4 address bytes then a 2-byte port.
fn parse_compact_v4(raw: &[u8]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len() / 6);
    for chunk in raw.as_chunks::<6>().0 {
        let ip = std::net::Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port == 0 {
            continue;
        }
        out.push(format!("{ip}:{port}"));
    }
    out
}

/// Decode the compact IPv6 peer list: 16 address bytes then a 2-byte port.
fn parse_compact_v6(raw: &[u8]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len() / 18);
    for chunk in raw.as_chunks::<18>().0 {
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&chunk[..16]);
        let ip = std::net::Ipv6Addr::from(octets);
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port == 0 {
            continue;
        }
        out.push(format!("[{ip}]:{port}"));
    }
    out
}

/// Parse a scrape response: a dict of hex info hash to a stat triple.
pub fn parse_scrape(body: &[u8], info_hash: &[u8; 20]) -> Result<ScrapeResult, String> {
    let dict = bencode::decode_dict(body).map_err(|e| format!("bad scrape response: {e}"))?;
    let hex: String = info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let entry = dict
        .dict(&hex)
        .ok_or_else(|| format!("scrape response has no entry for {hex}"))?;
    Ok(ScrapeResult {
        seeds: entry.int("complete").unwrap_or(0),
        peers: entry.int("incomplete").unwrap_or(0),
        downloaded: entry.int("downloaded").unwrap_or(0),
    })
}

/// Merge peer sources, keeping each address once (FR-25).
pub fn merge_peers(sets: &[Vec<String>]) -> Vec<String> {
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    for set in sets {
        for addr in set {
            seen.entry(addr.clone()).or_insert(());
        }
    }
    seen.into_keys().collect()
}

/// How long to wait before the next announce, given the reported interval.
pub fn next_interval(reported: u64) -> Duration {
    Duration::from_secs(reported.clamp(MIN_INTERVAL, 24 * 3600))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_compact_v4_peer_list() {
        // Two peers: 192.168.1.1:6881 and 10.0.0.5:51413.
        let mut raw = Vec::new();
        raw.extend_from_slice(&[192, 168, 1, 1]);
        raw.extend_from_slice(&6881u16.to_be_bytes());
        raw.extend_from_slice(&[10, 0, 0, 5]);
        raw.extend_from_slice(&51413u16.to_be_bytes());

        let result = parse_announce(&encode(&[
            (b"interval", bencode::Value::Int(1800)),
            (b"peers", bencode::Value::Bytes(raw.into())),
        ]))
        .unwrap();
        assert_eq!(result.peers, vec!["192.168.1.1:6881", "10.0.0.5:51413"]);
        assert_eq!(result.interval, 1800);
    }

    #[test]
    fn parses_a_compact_v6_peer_list() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        raw.extend_from_slice(&6881u16.to_be_bytes());
        let result = parse_announce(&encode(&[(
            b"peers6",
            bencode::Value::Bytes(raw.into()),
        )]))
        .unwrap();
        assert_eq!(result.peers6, vec!["[2001:db8::1]:6881"]);
    }

    #[test]
    fn parses_counts_and_warning() {
        let result = parse_announce(&encode(&[
            (b"complete", bencode::Value::Int(42)),
            (b"incomplete", bencode::Value::Int(7)),
            (b"warning message", bencode::Value::Bytes(b"slow down".to_vec().into())),
        ]))
        .unwrap();
        assert_eq!(result.seeds, Some(42));
        assert_eq!(result.peers_count, Some(7));
        assert_eq!(result.warning.as_deref(), Some("slow down"));
    }

    #[test]
    fn a_failure_reason_is_reported() {
        let result = parse_announce(&encode(&[(
            b"failure reason",
            bencode::Value::Bytes(b"torrent not registered".to_vec().into()),
        )]))
        .unwrap();
        assert!(result.is_failure());
        assert_eq!(result.failure.as_deref(), Some("torrent not registered"));
    }

    #[test]
    fn a_hostile_interval_is_clamped() {
        // A tracker asking for a 1-second interval must not be obeyed (NFR-20).
        let result = parse_announce(&encode(&[(b"interval", bencode::Value::Int(1))])).unwrap();
        assert_eq!(result.interval, MIN_INTERVAL);
        let result = parse_announce(&encode(&[(b"interval", bencode::Value::Int(999_999_999))])).unwrap();
        assert_eq!(result.interval, 24 * 3600);
    }

    #[test]
    fn a_malformed_response_is_rejected() {
        assert!(parse_announce(b"not bencode").is_err());
        assert!(parse_announce(b"").is_err());
    }

    #[test]
    fn zero_ports_are_dropped() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[1, 2, 3, 4]);
        raw.extend_from_slice(&0u16.to_be_bytes());
        let result = parse_announce(&encode(&[(b"peers", bencode::Value::Bytes(raw.into()))])).unwrap();
        assert!(result.peers.is_empty());
    }

    #[test]
    fn parses_a_scrape_response() {
        let hash = [0xABu8; 20];
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let mut entry = bencode::Dict::new();
        entry.insert_str("complete", bencode::Value::Int(9));
        entry.insert_str("downloaded", bencode::Value::Int(100));
        entry.insert_str("incomplete", bencode::Value::Int(3));
        let mut top = bencode::Dict::new();
        top.insert_str(&hex, bencode::Value::Dict(entry));

        let result = parse_scrape(&bencode::encode(&bencode::Value::Dict(top)), &hash).unwrap();
        assert_eq!(result.seeds, 9);
        assert_eq!(result.peers, 3);
        assert_eq!(result.downloaded, 100);
    }

    #[test]
    fn a_scrape_without_the_hash_is_an_error() {
        let hash = [0u8; 20];
        let empty = bencode::encode(&bencode::Value::Dict(bencode::Dict::new()));
        assert!(parse_scrape(&empty, &hash).is_err());
    }

    // ---- scheduling ---------------------------------------------------

    #[test]
    fn a_new_tracker_is_due_immediately() {
        let mut s = AnnounceScheduler::new();
        s.add("http://a/announce".into(), 0);
        assert_eq!(s.due(0), vec!["http://a/announce"]);
    }

    #[test]
    fn a_successful_announce_defers_the_next() {
        let mut s = AnnounceScheduler::new();
        s.add("http://a/announce".into(), 0);
        s.on_success("http://a/announce", 1800);
        assert!(s.due(0).is_empty(), "not due right after announcing");
        assert!(s.due(1799).is_empty());
        // Jitter is at most 10% of the interval, so it is due by 1980.
        assert!(!s.due(1980).is_empty(), "due again after the interval");
    }

    #[test]
    fn a_failure_backs_off_exponentially() {
        let mut s = AnnounceScheduler::new();
        s.add("http://a/announce".into(), 0);
        s.on_failure("http://a/announce", 0);
        let first = s.entries()[0].next_announce;
        assert!(first >= MIN_INTERVAL, "the first backoff is at least a minute");

        s.on_failure("http://a/announce", 0);
        let second = s.entries()[0].next_announce;
        assert!(second > first, "each failure backs off further");

        // Repeated failures stay bounded at an hour.
        for _ in 0..20 {
            s.on_failure("http://a/announce", 0);
        }
        assert!(s.entries()[0].next_announce <= 3600);
    }

    #[test]
    fn a_success_clears_the_failure_count() {
        let mut s = AnnounceScheduler::new();
        s.add("http://a/announce".into(), 0);
        s.on_failure("http://a/announce", 0);
        s.on_failure("http://a/announce", 0);
        assert_eq!(s.entries()[0].failures, 2);
        s.on_success("http://a/announce", 1800);
        assert_eq!(s.entries()[0].failures, 0);
        assert_eq!(s.entries()[0].status, TrackerStatus::Working);
    }

    #[test]
    fn lower_tiers_are_announced_first() {
        let mut s = AnnounceScheduler::new();
        s.add("http://backup/announce".into(), 1);
        s.add("http://primary/announce".into(), 0);
        assert_eq!(
            s.due(0),
            vec!["http://primary/announce", "http://backup/announce"]
        );
    }

    #[test]
    fn duplicate_urls_are_ignored() {
        let mut s = AnnounceScheduler::new();
        s.add("http://a/announce".into(), 0);
        s.add("http://a/announce".into(), 0);
        assert_eq!(s.entries().len(), 1);
    }

    #[test]
    fn merging_peer_sources_deduplicates() {
        let a = vec!["1.1.1.1:1".to_string(), "2.2.2.2:2".to_string()];
        let b = vec!["2.2.2.2:2".to_string(), "3.3.3.3:3".to_string()];
        let merged = merge_peers(&[a, b]);
        assert_eq!(merged.len(), 3);
        assert!(merged.contains(&"1.1.1.1:1".to_string()));
        assert!(merged.contains(&"3.3.3.3:3".to_string()));
    }

    /// Helper: encode a bencode dict from key/value pairs.
    fn encode(pairs: &[(&[u8], bencode::Value<'_>)]) -> Vec<u8> {
        let mut dict = bencode::Dict::new();
        for (k, v) in pairs {
            dict.insert_str(std::str::from_utf8(k).unwrap_or(""), v.clone());
        }
        bencode::encode(&bencode::Value::Dict(dict))
    }
}


