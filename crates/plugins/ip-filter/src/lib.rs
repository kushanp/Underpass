#![forbid(unsafe_code)]
//! IP blocklist (PLAN-safety.md S1).
//!
//! Loads a list of address ranges from a file or a URL and refuses every
//! peer inside one: no dial, no inbound connection, no µTP SYN answered.
//! Reads eMule `ipfilter.dat`, PeerGuardian `.p2p`, and plain lines of
//! addresses, ranges or CIDR blocks, gzipped or not. The ranges are kept
//! sorted and merged, so a check is a binary search; a list of a few
//! hundred thousand ranges takes a few megabytes.
//!
//! Loading runs on a thread of its own and the old list stays in force
//! until the new one is ready, so a slow download never holds up peers.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use underpass_plugin::{HostCtx, PeerFilter, Setting, SettingKind};

/// The largest list read, compressed or not.
const MAX_LIST_BYTES: usize = 128 * 1024 * 1024;
/// How often a list from a URL is fetched again, unless the user sets it.
const DEFAULT_REFRESH_HOURS: u64 = 24;

const SOURCE_KEY: &str = "source";
const REFRESH_KEY: &str = "refresh-hours";

/// Sorted, merged, inclusive address ranges.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Ranges {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl Ranges {
    /// Build from ranges in any order; overlapping and touching ones merge.
    pub fn new(mut v4: Vec<(u32, u32)>, mut v6: Vec<(u128, u128)>) -> Self {
        Self { v4: merge(&mut v4), v6: merge(&mut v6) }
    }

    pub fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `ip` is inside a range. An IPv4-mapped address is its IPv4 one.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match ip.to_canonical() {
            IpAddr::V4(v4) => inside(&self.v4, u32::from(v4)),
            IpAddr::V6(v6) => inside(&self.v6, u128::from(v6)),
        }
    }
}

fn merge<T: Copy + Ord + num::Step>(ranges: &mut Vec<(T, T)>) -> Vec<(T, T)> {
    ranges.retain(|(a, b)| a <= b);
    ranges.sort_unstable();
    let mut out: Vec<(T, T)> = Vec::with_capacity(ranges.len());
    for &(start, end) in ranges.iter() {
        match out.last_mut() {
            Some(last) if start <= last.1.next_or_max() => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out.shrink_to_fit();
    out
}

fn inside<T: Copy + Ord>(ranges: &[(T, T)], x: T) -> bool {
    let i = ranges.partition_point(|(start, _)| *start <= x);
    i > 0 && x <= ranges[i - 1].1
}

/// The one step `merge` needs: the next value, or the same at the top.
mod num {
    pub trait Step {
        fn next_or_max(self) -> Self;
    }
    impl Step for u32 {
        fn next_or_max(self) -> Self {
            self.saturating_add(1)
        }
    }
    impl Step for u128 {
        fn next_or_max(self) -> Self {
            self.saturating_add(1)
        }
    }
}

/// An IPv4 address, allowing the leading zeros eMule lists write
/// ("001.002.003.004"), which the standard parser refuses.
fn parse_v4(s: &str) -> Option<u32> {
    let mut parts = s.trim().split('.');
    let mut out = 0u32;
    for _ in 0..4 {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out = (out << 8) | u32::from(part.parse::<u8>().ok()?);
    }
    parts.next().is_none().then_some(out)
}

enum Range {
    V4(u32, u32),
    V6(u128, u128),
}

/// "a-b", "a/n" or "a", IPv4 or IPv6.
fn parse_range(s: &str) -> Option<Range> {
    let s = s.trim();
    if let Some((a, b)) = s.split_once('-') {
        if let (Some(a), Some(b)) = (parse_v4(a), parse_v4(b)) {
            return Some(Range::V4(a, b));
        }
        let a: Ipv6Addr = a.trim().parse().ok()?;
        let b: Ipv6Addr = b.trim().parse().ok()?;
        return Some(Range::V6(a.into(), b.into()));
    }
    if let Some((a, bits)) = s.split_once('/') {
        let bits: u32 = bits.trim().parse().ok()?;
        if let Some(a) = parse_v4(a) {
            if bits > 32 {
                return None;
            }
            let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
            return Some(Range::V4(a & mask, a | !mask));
        }
        let a: u128 = a.trim().parse::<Ipv6Addr>().ok()?.into();
        if bits > 128 {
            return None;
        }
        let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
        return Some(Range::V6(a & mask, a | !mask));
    }
    if let Some(a) = parse_v4(s) {
        return Some(Range::V4(a, a));
    }
    let a: u128 = s.parse::<Ipv6Addr>().ok()?.into();
    Some(Range::V6(a, a))
}

/// One line of a list: `None` for a comment, a blank, an allowed eMule
/// entry, or a line that is not a range.
fn parse_line(line: &str) -> Option<Range> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
        return None;
    }
    // eMule: "start - end , level , description". A level above 127 is
    // an address the list allows.
    let mut fields = line.split(',');
    let first = fields.next().unwrap_or("");
    if let Some(level) = fields.next() {
        if let Some(range) = parse_range(first) {
            let level: u32 = level.trim().parse().unwrap_or(0);
            return (level <= 127).then_some(range);
        }
    }
    if let Some(range) = parse_range(line) {
        return Some(range);
    }
    // PeerGuardian: "description:start-end". The description may hold
    // colons, so the range is what follows the last one.
    let (_, range) = line.rsplit_once(':')?;
    match parse_range(range)? {
        Range::V4(a, b) => Some(Range::V4(a, b)),
        Range::V6(..) => None,
    }
}

/// Parse a whole list; returns the ranges and how many lines were not
/// understood.
pub fn parse(text: &str) -> (Ranges, usize) {
    let (mut v4, mut v6, mut skipped) = (Vec::new(), Vec::new(), 0);
    for line in text.lines() {
        match parse_line(line) {
            Some(Range::V4(a, b)) => v4.push((a, b)),
            Some(Range::V6(a, b)) => v6.push((a, b)),
            None => {
                let t = line.trim();
                if !t.is_empty() && !t.starts_with('#') && !t.starts_with("//") && !t.contains(',') {
                    skipped += 1;
                }
            }
        }
    }
    (Ranges::new(v4, v6), skipped)
}

/// Whether `source` names a URL rather than a file.
fn is_url(source: &str) -> bool {
    let lower = source.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Read and parse the list at `source`, a file or a URL.
fn load(source: &str) -> Result<(Ranges, usize), String> {
    let source = source.trim();
    let bytes = if is_url(source) {
        underpass_tracker::http::get_file(source, MAX_LIST_BYTES).map_err(|e| e.to_string())?
    } else {
        let meta = std::fs::metadata(source).map_err(|e| e.to_string())?;
        if meta.len() > MAX_LIST_BYTES as u64 {
            return Err(format!("the list is larger than {} MiB", MAX_LIST_BYTES >> 20));
        }
        std::fs::read(source).map_err(|e| e.to_string())?
    };
    let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        underpass_tracker::http::decompress_gzip(&bytes, MAX_LIST_BYTES).map_err(|e| e.to_string())?
    } else {
        bytes
    };
    Ok(parse(&String::from_utf8_lossy(&bytes)))
}

/// The filter the engine asks; its list is swapped whole when a new one
/// loads.
#[derive(Default)]
struct Blocklist {
    ranges: RwLock<Arc<Ranges>>,
}

impl PeerFilter for Blocklist {
    fn accepts(&self, address: SocketAddr) -> bool {
        !self.ranges.read().unwrap_or_else(|e| e.into_inner()).contains(address.ip())
    }
}

/// A list being loaded: its ranges and the lines not understood, or why not.
type Loading = Receiver<Result<(Ranges, usize), String>>;

#[derive(Default)]
pub struct Builtin {
    filter: Arc<Blocklist>,
    /// The list being loaded, and from where.
    loading: Option<(String, Loading)>,
    /// When a list from a URL is fetched again.
    refresh_at: Option<Instant>,
}

impl Builtin {
    fn source(ctx: &HostCtx<'_>) -> Option<String> {
        ctx.setting(SOURCE_KEY)
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn refresh_every(ctx: &HostCtx<'_>) -> Option<Duration> {
        let hours = ctx
            .setting(REFRESH_KEY)
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_REFRESH_HOURS);
        (hours > 0).then(|| Duration::from_secs(hours * 3600))
    }

    /// Start loading the configured list; with none, clear the filter.
    fn reload(&mut self, ctx: &HostCtx<'_>) {
        self.refresh_at = None;
        let Some(source) = Self::source(ctx) else {
            self.loading = None;
            *self.filter.ranges.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(Ranges::default());
            return;
        };
        let (tx, rx) = mpsc::channel();
        let from = source.clone();
        let spawned = std::thread::Builder::new()
            .name("ip-filter load".into())
            .spawn(move || {
                let _ = tx.send(load(&from));
            });
        match spawned {
            Ok(_) => self.loading = Some((source, rx)),
            Err(e) => underpass_log::warn!("IP blocklist: could not start loading: {e}"),
        }
    }
}

impl underpass_plugin::Plugin for Builtin {
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "ip-filter",
            name: "IP blocklist",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: true,
        }
    }

    fn init(&mut self, reg: &mut underpass_plugin::Registrar, ctx: &mut HostCtx<'_>) -> underpass_plugin::Result<()> {
        reg.peer_filters.push(self.filter.clone());
        self.reload(ctx);
        Ok(())
    }

    fn settings(&self) -> &'static [Setting] {
        &[
            Setting {
                key: SOURCE_KEY,
                label: "Blocklist file or URL",
                kind: SettingKind::File {
                    description: "Blocklists",
                    pattern: "*.dat;*.p2p;*.txt;*.gz",
                },
            },
            Setting {
                key: REFRESH_KEY,
                label: "Fetch a URL again every (hours, 0 never)",
                kind: SettingKind::Text,
            },
        ]
    }

    fn validate_setting(&self, key: &str, value: &str) -> underpass_plugin::Result<()> {
        match key {
            SOURCE_KEY if !is_url(value) && !std::path::Path::new(value.trim()).is_file() => {
                Err(format!("{} is not a file or an http(s) URL", value.trim()))
            }
            REFRESH_KEY if value.trim().parse::<u64>().is_err() => Err("enter a whole number of hours".into()),
            _ => Ok(()),
        }
    }

    fn setting_changed(&mut self, _key: &str, ctx: &mut HostCtx<'_>) {
        self.reload(ctx);
    }

    fn tick(&mut self, ctx: &mut HostCtx<'_>) {
        if let Some((source, rx)) = &self.loading {
            match rx.try_recv() {
                Ok(Ok((ranges, skipped))) => {
                    underpass_log::info!(
                        "IP blocklist: {} range(s) from {source}{}",
                        ranges.len(),
                        if skipped > 0 { format!(", {skipped} line(s) not understood") } else { String::new() }
                    );
                    *self.filter.ranges.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(ranges);
                    self.refresh_at = is_url(source)
                        .then(|| Self::refresh_every(ctx))
                        .flatten()
                        .map(|every| Instant::now() + every);
                    self.loading = None;
                }
                Ok(Err(e)) => {
                    // The list in force stays; a URL is tried again later.
                    underpass_log::warn!("IP blocklist: {source} could not be loaded: {e}");
                    self.refresh_at = is_url(source).then(|| Instant::now() + Duration::from_secs(3600));
                    self.loading = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.loading = None,
            }
        } else if self.refresh_at.is_some_and(|at| Instant::now() >= at) {
            self.reload(ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn every_format_is_read() {
        let text = "\
# a comment
// another
001.002.003.000 - 001.002.003.255 , 000 , eMule entry
005.000.000.000 - 005.000.000.255 , 200 , allowed by its level
Some ISP: with colons:9.9.9.0-9.9.9.9
10.0.0.0/8
8.8.8.8
2001:db8::/32
2001:470::1 - 2001:470::ff
garbage here
";
        let (ranges, skipped) = parse(text);
        assert_eq!(skipped, 1);
        for s in ["1.2.3.0", "1.2.3.255", "9.9.9.5", "10.200.0.1", "8.8.8.8", "2001:db8::5", "2001:470::80", "::ffff:1.2.3.4"] {
            assert!(ranges.contains(ip(s)), "{s}");
        }
        for s in ["1.2.4.0", "5.0.0.1", "9.9.9.10", "8.8.8.9", "2001:470::100", "11.0.0.0"] {
            assert!(!ranges.contains(ip(s)), "{s}");
        }
    }

    #[test]
    fn ranges_merge_and_search() {
        let r = Ranges::new(vec![(10, 20), (21, 30), (5, 12), (40, 50), (u32::MAX, u32::MAX)], vec![]);
        assert_eq!(r.v4, vec![(5, 30), (40, 50), (u32::MAX, u32::MAX)]);
        let has = |n: u32| r.contains(IpAddr::V4(Ipv4Addr::from(n)));
        assert!(has(5) && has(30) && has(45) && has(u32::MAX));
        assert!(!has(4) && !has(31) && !has(51));
    }

    #[test]
    fn a_v4_address_with_leading_zeros_is_read_and_a_bad_one_is_not() {
        assert_eq!(parse_v4("001.002.003.004"), Some(0x01020304));
        assert_eq!(parse_v4("1.2.3"), None);
        assert_eq!(parse_v4("1.2.3.4.5"), None);
        assert_eq!(parse_v4("256.1.1.1"), None);
        assert_eq!(parse_v4("1.2.3.-4"), None);
    }

    #[test]
    fn the_filter_refuses_what_its_list_holds() {
        let filter = Blocklist::default();
        assert!(filter.accepts("1.2.3.4:6881".parse().unwrap()));
        *filter.ranges.write().unwrap() = Arc::new(parse("1.2.3.0/24").0);
        assert!(!filter.accepts("1.2.3.4:6881".parse().unwrap()));
        assert!(filter.accepts("1.2.4.4:6881".parse().unwrap()));
    }

    #[test]
    fn mutated_lists_never_panic_the_parser() {
        // A list from a URL is a stranger's text (PLAN-safety.md S7).
        let seed = "001.002.003.000 - 001.002.003.255 , 000 , x\nname:9.9.9.0-9.9.9.9\n10.0.0.0/8\n2001:db8::/32\n::1 - ::ff\n";
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let special = b"0123456789.:-/, \n#ff";
        for round in 0..20_000 {
            let mut bytes = seed.as_bytes().to_vec();
            for _ in 0..1 + next() % 6 {
                let i = (next() as usize) % bytes.len().max(1);
                match next() % 3 {
                    0 if !bytes.is_empty() => bytes[i] = special[(next() as usize) % special.len()],
                    1 if !bytes.is_empty() => {
                        bytes.remove(i);
                    }
                    _ => bytes.insert(i.min(bytes.len()), special[(next() as usize) % special.len()]),
                }
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let result = std::panic::catch_unwind(|| parse(&text));
            assert!(result.is_ok(), "round {round}: {text:?}");
        }
        // Prefix lengths at and past the edges.
        for line in ["1.2.3.4/0", "1.2.3.4/32", "1.2.3.4/33", "::/0", "::/128", "::/129", "9.9.9.9-1.1.1.1"] {
            let _ = parse(line);
        }
    }

    #[test]
    fn a_list_on_disk_loads_gzipped_or_not() {
        let dir = std::env::temp_dir().join(format!("ip-filter-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("list.p2p");
        std::fs::write(&plain, "bad:1.1.1.0-1.1.1.255\n").unwrap();
        let (ranges, _) = load(plain.to_str().unwrap()).unwrap();
        assert!(ranges.contains(ip("1.1.1.1")));
        // A gzip stream of stored blocks: the header, one final stored
        // block, then the CRC and size the reader does not need to check.
        let body = b"2.2.2.2\n";
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 1];
        gz.extend_from_slice(&(body.len() as u16).to_le_bytes());
        gz.extend_from_slice(&(!(body.len() as u16)).to_le_bytes());
        gz.extend_from_slice(body);
        gz.extend_from_slice(&[0; 8]);
        let packed = dir.join("list.gz");
        std::fs::write(&packed, &gz).unwrap();
        match load(packed.to_str().unwrap()) {
            Ok((ranges, _)) => assert!(ranges.contains(ip("2.2.2.2"))),
            Err(e) => panic!("gzip list: {e}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
