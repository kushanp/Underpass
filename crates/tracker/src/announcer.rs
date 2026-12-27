//! Announcing a torrent to its trackers, synchronously (FR-20, NFR-20).
//!
//! The engine calls [`Announcer::due`]` on each tick to learn which trackers are
//! ready, and [`Announcer::run`]` to perform those announces. The work is
//! blocking by design: it happens on a worker thread the engine owns, never on
//! the UI thread (FR-42), and a tracker that does not answer is bounded by a
//! read timeout rather than by stalling the client.

use crate::announce::{scrape_url, Announce, Event};
use crate::http::{self, TrackerError};
use crate::{AnnounceScheduler, TrackerStatus};
use underpass_core::bencode;
use std::time::Duration;

/// What one announce produced (FR-20, FR-14).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    /// Peers the tracker returned, as `ip:port`.
    pub peers: Vec<String>,
    /// The tracker's swarm counts, when it reported them.
    pub seeds: Option<i64>,
    pub leechers: Option<i64>,
    /// The interval the tracker asked for.
    pub interval: u64,
    /// A tracker refusal, e.g. an unregistered info hash.
    pub failure: Option<String>,
    /// A warning, e.g. "this tracker is overloaded".
    pub warning: Option<String>,
}

impl Outcome {
    pub fn is_failure(&self) -> bool {
        self.failure.is_some()
    }
}

/// Counters for the log and the support bundle (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnnounceCounters {
    pub announces_sent: u64,
    pub announces_ok: u64,
    pub announces_failed: u64,
    pub peers_received: u64,
}

/// How long a `stopped` announce waits for each packet's reply. Its answer
/// is never used; the wait only lets a tracker that is up see the request.
pub const STOP_TIMEOUT: Duration = Duration::from_millis(1500);

/// A `stopped` announce, detached from its torrent so it can be sent from
/// any thread after the torrent is paused, removed, or the client exits
/// (BEP 3). Without it a tracker keeps handing out our address for up to an
/// interval after we have gone.
#[derive(Debug, Clone)]
pub struct StopAnnounce {
    trackers: Vec<String>,
    request: Announce,
    /// A hybrid's v2 hash, whose swarm is told as well.
    also: Option<[u8; 20]>,
}

impl StopAnnounce {
    /// The trackers it goes to.
    pub fn trackers(&self) -> &[String] {
        &self.trackers
    }

    /// Send it to every tracker at once, each bounded by `timeout`, and
    /// return how many acknowledged it.
    ///
    /// The trackers are told in parallel so one that is down costs no more
    /// than the timeout, however many there are.
    pub fn send(&self, timeout: Duration) -> usize {
        std::thread::scope(|scope| {
            let sends: Vec<_> = self
                .trackers
                .iter()
                .map(|url| {
                    scope.spawn(move || {
                        let acked = send_stop(url, &self.request, timeout);
                        if let Some(hash) = self.also {
                            send_stop(url, &Announce { info_hash: hash, ..self.request.clone() }, timeout);
                        }
                        acked
                    })
                })
                .collect();
            sends
                .into_iter()
                .map(|s| s.join().unwrap_or(false))
                .filter(|&acked| acked)
                .count()
        })
    }
}

/// Send one `stopped` announce, reporting whether the tracker answered.
fn send_stop(url: &str, request: &Announce, timeout: Duration) -> bool {
    if crate::udp::is_udp_url(url) {
        return crate::udp::announce_within(url, request, timeout, 1).is_ok();
    }
    http::get_within(&request.to_url(url), timeout).is_ok_and(|r| r.status == 200)
}

/// Announce `request` to one tracker and parse the reply.
///
/// The transport follows the URL's scheme: HTTP and HTTPS are one HTTP
/// request, and a `udp://` tracker is the BEP 15 binary exchange (FR-20).
fn announce_with(tracker: &str, request: &Announce) -> Result<Outcome, TrackerError> {
    if crate::udp::is_udp_url(tracker) {
        return crate::udp::announce(tracker, request);
    }
    let response = http::get(&request.to_url(tracker))?;
    if response.status != 200 {
        return Err(TrackerError::Status(response.status));
    }
    parse_announce_body(&response.body)
}

/// Performs announces for one torrent.
pub struct Announcer {
    scheduler: AnnounceScheduler,
    request: Announce,
    /// A hybrid's v2 hash: every announce is repeated under it, so the
    /// torrent is found in its v2 swarm as well (BEP 52).
    also: Option<[u8; 20]>,
    counters: AnnounceCounters,
    /// The time the scheduler compares against, in seconds.
    now: u64,
}

impl Announcer {
    /// Build an announcer for a torrent with `trackers`.
    pub fn new(request: Announce, trackers: Vec<(String, usize)>, now: u64) -> Self {
        let mut scheduler = AnnounceScheduler::new();
        for (url, tier) in trackers {
            scheduler.add(url, tier);
        }
        Self {
            scheduler,
            request,
            also: None,
            counters: AnnounceCounters::default(),
            now,
        }
    }

    pub fn counters(&self) -> AnnounceCounters {
        self.counters
    }

    /// The trackers that are due, lowest tier first (NFR-20).
    pub fn due(&self) -> Vec<String> {
        self.scheduler.due(self.now)
    }

    pub fn has_trackers(&self) -> bool {
        !self.scheduler.is_empty()
    }

    /// The next announce time, for the UI's "next re-announce" display.
    pub fn next_announce(&self) -> u64 {
        self.scheduler
            .entries()
            .iter()
            .map(|e| e.next_announce)
            .min()
            .unwrap_or(0)
    }

    /// Perform every announce that is due, returning the peers found.
    ///
    /// The caller owns the clock, so `tick` advances it and the schedule is
    /// deterministic rather than tied to a wall clock.
    pub fn run(&mut self) -> Vec<String> {
        let mut found = Vec::new();
        for url in self.due() {
            self.counters.announces_sent += 1;
            let request = self.request_for(&url);
            match announce_with(&url, &request) {
                Ok(outcome) => {
                    self.counters.announces_ok += 1;
                    self.counters.peers_received += outcome.peers.len() as u64;
                    let status = if outcome.is_failure() {
                        // A refusal is not a transport failure: the tracker
                        // answered, and its answer is authoritative.
                        underpass_log::warn!("tracker refused: {}", outcome.failure.unwrap_or_default());
                        TrackerStatus::Rejected
                    } else if let Some(w) = &outcome.warning {
                        underpass_log::warn!("tracker warning: {w}");
                        TrackerStatus::Warning
                    } else {
                        TrackerStatus::Working
                    };
                    found.extend(outcome.peers);
                    // The v2 swarm's answer only adds peers: the schedule
                    // follows the torrent's own hash.
                    if let Some(also) = self.also.filter(|_| status != TrackerStatus::Rejected) {
                        match announce_with(&url, &Announce { info_hash: also, ..request }) {
                            Ok(v2) if !v2.is_failure() => {
                                self.counters.peers_received += v2.peers.len() as u64;
                                found.extend(v2.peers);
                            }
                            Ok(_) => {}
                            Err(e) => underpass_log::debug!(
                                "v2 announce to {} failed: {e}",
                                self.url_without_query(&url)
                            ),
                        }
                    }
                    self.scheduler
                        .on_reply(&url, outcome.interval.max(crate::MIN_INTERVAL), status);
                }
                Err(e) => {
                    self.counters.announces_failed += 1;
                    underpass_log::debug!("announce to {} failed: {e}", self.url_without_query(&url));
                    // Back off exponentially, so a dead tracker does not cost
                    // a connect on every tick (NFR-20).
                    self.scheduler.on_failure(&url, self.now);
                }
            }
        }
        found
    }

    /// Announce to one tracker and parse the reply.
    ///
    /// The transport follows the URL's scheme: HTTP and HTTPS are one HTTP
    /// request, and a `udp://` tracker is the BEP 15 binary exchange (FR-20).
    pub fn announce_once(&self, tracker: &str) -> Result<Outcome, TrackerError> {
        announce_with(tracker, &self.request)
    }

    /// The next request to one tracker. A tracker that has not answered since
    /// the torrent started, as one just added has not, is told `started`
    /// even when the others have moved on (BEP 3).
    fn request_for(&self, tracker: &str) -> Announce {
        let mut request = self.request.clone();
        let knows_us = self.scheduler.entries().iter().any(|e| e.url == tracker && e.answered);
        if request.event == Event::None && !knows_us {
            request.event = Event::Started;
        }
        request
    }

    /// Scrape a tracker for this torrent's swarm counts (FR-22).
    pub fn scrape_once(&self, tracker: &str) -> Result<crate::ScrapeResult, TrackerError> {
        if crate::udp::is_udp_url(tracker) {
            let mut entries = crate::udp::scrape(tracker, &[self.request.info_hash])?;
            return entries
                .pop()
                .ok_or(TrackerError::Malformed("the scrape returned no entry"));
        }
        let url = scrape_url(tracker, &[self.request.info_hash]);
        let response = http::get(&url)?;
        if response.status != 200 {
            return Err(TrackerError::Status(response.status));
        }
        crate::parse_scrape(&response.body, &self.request.info_hash).map_err(|_| {
            TrackerError::Malformed("the scrape response has no entry for this hash")
        })
    }

    /// Set the announce state for a new transfer.
    pub fn set_progress(&mut self, uploaded: u64, downloaded: u64, left: u64, event: Event) {
        self.request.uploaded = uploaded;
        self.request.downloaded = downloaded;
        self.request.left = left;
        self.request.event = event;
    }

    /// Build the `stopped` announce for a torrent that is going away, or
    /// `None` when no tracker has heard from us since it last started.
    ///
    /// The trackers it names are due again at once, so when the torrent
    /// restarts its first announce goes out straight away; the caller sends
    /// that one as `started` (BEP 3).
    pub fn stop(&mut self, uploaded: u64, downloaded: u64, left: u64) -> Option<StopAnnounce> {
        let trackers = self.scheduler.take_answered(self.now);
        self.stop_for(trackers, uploaded, downloaded, left)
    }

    /// Replace the torrent's trackers. Those in both lists keep their
    /// schedule; the result is the `stopped` announce owed to the ones taken
    /// away, or `None` when none of them has heard from us.
    pub fn set_trackers(
        &mut self,
        trackers: Vec<(String, usize)>,
        uploaded: u64,
        downloaded: u64,
        left: u64,
    ) -> Option<StopAnnounce> {
        let gone = self.scheduler.replace(trackers, self.now);
        self.stop_for(gone, uploaded, downloaded, left)
    }

    fn stop_for(&self, trackers: Vec<String>, uploaded: u64, downloaded: u64, left: u64) -> Option<StopAnnounce> {
        if trackers.is_empty() {
            return None;
        }
        let mut request = self.request.clone();
        request.uploaded = uploaded;
        request.downloaded = downloaded;
        request.left = left;
        request.event = Event::Stopped;
        // A departing client wants no peers back.
        request.numwant = Some(0);
        Some(StopAnnounce { trackers, request, also: self.also })
    }

    /// A hybrid's truncated v2 hash, to announce under as well (BEP 52).
    /// Ignored when it is the torrent's own hash, as a v2-only one's is.
    pub fn set_v2_hash(&mut self, hash: Option<[u8; 20]>) {
        self.also = hash.filter(|h| *h != self.request.info_hash);
    }

    /// Advance the clock, so the schedule advances with the engine's tick.
    pub fn tick(&mut self, elapsed_secs: u64) {
        self.now = self.now.saturating_add(elapsed_secs);
    }

    /// The scheduler, for tests and for a status display.
    pub fn scheduler(&self) -> &AnnounceScheduler {
        &self.scheduler
    }

    pub fn seconds_until(&self, entry: &crate::TrackerEntry) -> u64 {
        entry.next_announce.saturating_sub(self.now)
    }

    /// The port peers are told to dial.
    ///
    /// This is settable because port mapping can grant a different port long
    /// after the torrent was added, and every tracker has to learn the new one
    /// (FR-23).
    pub fn port(&self) -> u16 {
        self.request.port
    }

    /// Point future announces at a different port, for a mapped port (FR-23).
    pub fn set_port(&mut self, port: u16) {
        if port != 0 {
            self.request.port = port;
        }
    }

    /// A tracker's URL without its query, which must never be logged: the query
    /// carries the passkey (NFR-35).
    fn url_without_query(&self, url: &str) -> String {
        url.split('?').next().unwrap_or(url).to_string()
    }
}

/// Parse a bencode announce body into an [`Outcome`] (FR-20).
pub fn parse_announce_body(body: &[u8]) -> Result<Outcome, TrackerError> {
    let dict = bencode::decode_dict(body)
        .map_err(|_| TrackerError::Malformed("the announce response is not bencode"))?;
    let mut out = Outcome::default();

    if let Some(failure) = dict.bytes("failure reason") {
        out.failure = Some(String::from_utf8_lossy(failure).into_owned());
        return Ok(out);
    }
    if let Some(warning) = dict.bytes("warning message") {
        out.warning = Some(String::from_utf8_lossy(warning).into_owned());
    }
    out.interval = dict
        .int("interval")
        .map(|v| (v as u64).clamp(crate::MIN_INTERVAL, 24 * 3600))
        .unwrap_or(crate::DEFAULT_INTERVAL);
    out.seeds = dict.int("complete");
    out.leechers = dict.int("incomplete");

    if let Some(raw) = dict.bytes("peers") {
        out.peers = parse_compact_v4(raw);
    }
    if let Some(raw) = dict.bytes("peers6") {
        out.peers.extend(parse_compact_v6(raw));
    }
    // A non-compact list of dicts, which some trackers still send.
    if let Some(list) = dict.list("peers") {
        for entry in list {
            let bencode::Value::Dict(peer) = entry else {
                continue;
            };
            let Some(ip) = peer.bytes("ip") else { continue };
            let port = peer.int("port").unwrap_or(0);
            if port <= 0 || port > 65535 {
                continue;
            }
            out.peers
                .push(format!("{}:{}", String::from_utf8_lossy(ip), port));
        }
    }
    Ok(out)
}

/// Decode the compact 6-byte IPv4 peer form.
fn parse_compact_v4(raw: &[u8]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len() / 6);
    for chunk in raw.as_chunks::<6>().0 {
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port == 0 {
            continue;
        }
        out.push(format!(
            "{}.{}.{}.{}:{}",
            chunk[0], chunk[1], chunk[2], chunk[3], port
        ));
    }
    out
}

/// Decode the compact 18-byte IPv6 peer form.
fn parse_compact_v6(raw: &[u8]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len() / 18);
    for chunk in raw.as_chunks::<18>().0 {
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port == 0 {
            continue;
        }
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&chunk[..16]);
        let ip = std::net::Ipv6Addr::from(octets);
        out.push(format!("[{ip}]:{port}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Announce {
        let mut hash = [0u8; 20];
        for (i, chunk) in b"dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c"
            .chunks(2)
            .enumerate()
        {
            hash[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
        }
        let mut id = [0u8; 20];
        id[..7].copy_from_slice(b"-UP0100");
        Announce::new(hash, id, 6881, 1000)
    }

    /// Build a bencode dictionary from owned values, so the encoded bytes do
    /// not borrow the test's locals.
    fn bencode_of(pairs: Vec<(&str, bencode::Value<'static>)>) -> Vec<u8> {
        let mut d = bencode::Dict::new();
        for (k, v) in pairs {
            d.insert_str(k, v);
        }
        bencode::encode(&bencode::Value::Dict(d))
    }

    #[test]
    fn a_compact_peer_list_is_decoded() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[192, 168, 1, 1]);
        raw.extend_from_slice(&6881u16.to_be_bytes());
        raw.extend_from_slice(&[10, 0, 0, 5]);
        raw.extend_from_slice(&51413u16.to_be_bytes());
        let body = bencode_of(vec![("peers", bencode::Value::Bytes(raw.into()))]);
        let out = parse_announce_body(&body).unwrap();
        assert_eq!(out.peers, vec!["192.168.1.1:6881", "10.0.0.5:51413"]);
    }

    #[test]
    fn an_ipv6_peer_list_is_decoded() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        raw.extend_from_slice(&6881u16.to_be_bytes());
        let body = bencode_of(vec![("peers6", bencode::Value::Bytes(raw.into()))]);
        let out = parse_announce_body(&body).unwrap();
        assert_eq!(out.peers, vec!["[2001:db8::1]:6881"]);
    }

    #[test]
    fn a_non_compact_peer_list_is_decoded() {
        let mut peer = bencode::Dict::new();
        peer.insert_str("ip", bencode::Value::Bytes(b"1.2.3.4".to_vec().into()));
        peer.insert_int("port", bencode::Value::Int(6881));
        let body = bencode_of(vec![(
            "peers",
            bencode::Value::List(vec![bencode::Value::Dict(peer)]),
        )]);
        let out = parse_announce_body(&body).unwrap();
        assert_eq!(out.peers, vec!["1.2.3.4:6881"]);
    }

    #[test]
    fn swarm_counts_and_interval_are_read() {
        let body = bencode_of(vec![
            ("complete", bencode::Value::Int(274)),
            ("incomplete", bencode::Value::Int(55)),
            ("interval", bencode::Value::Int(1800)),
        ]);
        let out = parse_announce_body(&body).unwrap();
        assert_eq!(out.seeds, Some(274));
        assert_eq!(out.leechers, Some(55));
        assert_eq!(out.interval, 1800);
    }

    #[test]
    fn a_failure_reason_is_returned_not_treated_as_empty() {
        let body = bencode_of(vec![(
            "failure reason",
            bencode::Value::Bytes(b"unregistered info hash".to_vec().into()),
        )]);
        let out = parse_announce_body(&body).unwrap();
        assert!(out.is_failure());
        assert_eq!(out.failure.as_deref(), Some("unregistered info hash"));
    }

    #[test]
    fn a_hostile_interval_is_clamped() {
        // A tracker asking for a 1-second interval must not be obeyed.
        let body = bencode_of(vec![("interval", bencode::Value::Int(1))]);
        assert_eq!(parse_announce_body(&body).unwrap().interval, crate::MIN_INTERVAL);
        let body = bencode_of(vec![("interval", bencode::Value::Int(999_999_999))]);
        assert_eq!(parse_announce_body(&body).unwrap().interval, 24 * 3600);
    }

    #[test]
    fn a_malformed_body_is_rejected() {
        assert!(parse_announce_body(b"not bencode").is_err());
        assert!(parse_announce_body(b"").is_err());
    }

    #[test]
    fn an_announcer_with_no_trackers_never_announces() {
        let mut a = Announcer::new(request(), vec![], 0);
        assert!(!a.has_trackers());
        assert!(a.due().is_empty());
        assert!(a.run().is_empty());
    }

    #[test]
    fn a_tracker_is_due_on_the_first_run_then_not_again() {
        let mut a = Announcer::new(
            request(),
            vec![("http://tracker.invalid/announce".into(), 0)],
            0,
        );
        assert!(a.has_trackers());
        // It is due, but the request fails, so the schedule backs off.
        let _ = a.run();
        assert!(a.due().is_empty(), "a failure defers the next announce");
        assert!(a.counters().announces_sent >= 1);
        assert!(a.counters().announces_failed >= 1);
        let tracker = &a.scheduler().entries()[0];
        assert_eq!(tracker.status, TrackerStatus::Failed);
        let remaining = a.seconds_until(tracker);
        assert!(remaining > 1);
        a.tick(1);
        assert_eq!(a.seconds_until(&a.scheduler().entries()[0]), remaining - 1);
    }

    #[test]
    fn a_lower_tier_is_announced_first() {
        let a = Announcer::new(
            request(),
            vec![
                ("http://backup.invalid/announce".into(), 1),
                ("http://primary.invalid/announce".into(), 0),
            ],
            0,
        );
        let due = a.due();
        assert_eq!(due[0], "http://primary.invalid/announce");
        assert_eq!(due[1], "http://backup.invalid/announce");
    }

    #[test]
    fn progress_is_reflected_in_the_next_announce() {
        let mut a = Announcer::new(
            request(),
            vec![("http://t.invalid/announce".into(), 0)],
            0,
        );
        a.set_progress(1000, 2000, 500_000, Event::Started);
        // The request the announcer builds carries the new numbers.
        let url = a.request.to_url("http://t.invalid/announce");
        assert!(url.contains("uploaded=1000"));
        assert!(url.contains("downloaded=2000"));
        assert!(url.contains("left=500000"));
        assert!(url.contains("event=started"));
    }

    #[test]
    fn a_passkey_is_never_part_of_a_logged_url() {
        // The query carries the passkey, so only the path is ever reported.
        let a = Announcer::new(request(), vec![], 0);
        let stripped = a.url_without_query("http://t.example/ann?passkey=SECRET&info_hash=x");
        assert_eq!(stripped, "http://t.example/ann");
        assert!(!stripped.contains("SECRET"));
    }
}
