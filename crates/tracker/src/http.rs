//! A minimal HTTP/1.1 client for tracker announce and scrape (FR-20, FR-22).
//!
//! Tracker traffic is one GET and one response, so this is a request writer and
//! a response reader, nothing more. A full HTTP stack would bring connection
//! pooling, header maps, and a body reader state machine that the memory budget
//! cannot spare (C-2, NFR-1).
//!
//! What it does handle, because trackers use all of it:
//! - `Content-Length` and chunked transfer encoding,
//! - `Content-Encoding: gzip` and `deflate` (some trackers compress),
//! - `Transfer-Encoding: chunked`, which many announce responses use.

use std::io::{Read, Write};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The largest response accepted (NFR-25, MAX_RESPONSE_BYTES).
pub const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// How long to wait for a connect or a response.
const IO_TIMEOUT: Duration = Duration::from_secs(20);
/// The client name sent as the user agent, followed by the build date; some
/// trackers rate-limit unknown clients.
const USER_AGENT: &str = "Underpass";

/// Anything that can go wrong talking to a tracker, HTTP or UDP (FR-20).
///
/// One type covers both transports so the announcer can report a failure
/// without knowing which one it used.
#[derive(Debug)]
pub enum TrackerError {
    /// The URL could not be understood.
    BadUrl(String),
    /// The scheme is not one this client speaks.
    UnsupportedScheme(String),
    /// The connect, write, or read failed.
    Io(std::io::Error),
    /// The response was malformed, or larger than the cap.
    Malformed(&'static str),
    /// The response body was too large (NFR-25).
    TooLarge,
    /// The response was not a success status.
    Status(u16),
    /// The response body could not be uncompressed.
    Decode(&'static str),
    /// A UDP tracker did not answer within the time allowed.
    Timeout,
    /// A UDP tracker answered with its error action and a message.
    Tracker(String),
}

impl std::fmt::Display for TrackerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackerError::BadUrl(u) => write!(f, "bad url: {u}"),
            TrackerError::UnsupportedScheme(s) => write!(f, "unsupported scheme: {s}"),
            TrackerError::Io(e) => write!(f, "io: {e}"),
            TrackerError::Malformed(m) => write!(f, "malformed response: {m}"),
            TrackerError::TooLarge => write!(f, "response exceeds the size limit"),
            TrackerError::Status(c) => write!(f, "HTTP server answered {c}"),
            TrackerError::Decode(m) => write!(f, "could not decode the response: {m}"),
            TrackerError::Timeout => write!(f, "the tracker did not answer"),
            TrackerError::Tracker(m) => write!(f, "the tracker said: {m}"),
        }
    }
}

impl std::error::Error for TrackerError {}

impl From<std::io::Error> for TrackerError {
    fn from(e: std::io::Error) -> Self {
        TrackerError::Io(e)
    }
}

/// The parts of a URL this client needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    /// The path and query, starting with `/`.
    pub target: String,
}

impl Url {
    /// Split a URL into its parts.
    pub fn parse(url: &str) -> Result<Self, TrackerError> {
        let url = url.split('#').next().unwrap_or(url);
        if url.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(TrackerError::Malformed("invalid character in URL"));
        }
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| TrackerError::BadUrl(url.to_string()))?;
        let scheme = scheme.to_ascii_lowercase();
        // Split the authority from the path.
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        // The authority may carry a port and may have userinfo, which is
        // unusual for a tracker but harmless to strip.
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (
                h.to_string(),
                p.parse().unwrap_or(80),
            ),
            _ => (
                authority.to_string(),
                match scheme.as_str() {
                    "https" => 443,
                    _ => 80,
                },
            ),
        };
        if host.is_empty() {
            return Err(TrackerError::BadUrl(url.to_string()));
        }
        Ok(Url {
            scheme,
            host,
            port,
            target: if path.starts_with('?') { format!("/{path}") } else { path.to_string() },
        })
    }
}

/// The result of a GET: the status and the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    /// The `Location` header, when the response is a redirect.
    pub location: Option<String>,
}

/// The largest number of redirects followed before giving up. A tracker or
/// proxy list that redirects more than a couple of times is misconfigured.
const MAX_REDIRECTS: u8 = 5;

/// GET `url` and return the response body, following redirects.
pub fn get(url: &str) -> Result<Response, TrackerError> {
    get_within(url, IO_TIMEOUT)
}

/// [`get`], with `timeout` bounding the connect and each read and write.
///
/// A `stopped` announce uses a short one: nobody waits for its answer, and an
/// exit must not hang on a tracker that is gone.
pub fn get_within(url: &str, timeout: Duration) -> Result<Response, TrackerError> {
    get_limited(url, timeout, MAX_RESPONSE_BYTES)
}

/// Fetch metainfo using the active network transport and the torrent parser's size limit.
pub fn get_torrent_file(url: &str) -> Result<Vec<u8>, TrackerError> {
    let response = get_limited(url, IO_TIMEOUT, underpass_core::torrent::MAX_METADATA_BYTES)?;
    if !(200..300).contains(&response.status) {
        return Err(TrackerError::Status(response.status));
    }
    Ok(response.body)
}

/// Fetch a file of at most `cap` bytes, such as a blocklist, through the
/// active network transport.
pub fn get_file(url: &str, cap: usize) -> Result<Vec<u8>, TrackerError> {
    let response = get_limited(url, IO_TIMEOUT, cap)?;
    if !(200..300).contains(&response.status) {
        return Err(TrackerError::Status(response.status));
    }
    Ok(response.body)
}

/// Where `url` redirects to, without going there; `None` when it answers with
/// anything but a redirect.
pub fn redirect_target(url: &str) -> Result<Option<String>, TrackerError> {
    let (response, _) = get_once(url, IO_TIMEOUT, MAX_RESPONSE_BYTES, false)?;
    match response.status {
        301 | 302 | 303 | 307 | 308 => response.location.map(|l| resolve_location(url, &l)).transpose(),
        200..=299 => Ok(None),
        status => Err(TrackerError::Status(status)),
    }
}

/// Decompress a gzip file to at most `cap` bytes.
pub fn decompress_gzip(data: &[u8], cap: usize) -> Result<Vec<u8>, TrackerError> {
    gunzip(data, cap)
}

fn get_limited(url: &str, timeout: Duration, cap: usize) -> Result<Response, TrackerError> {
    follow(url, timeout, cap, None)
}

/// GET `url`, following redirects. `origin_public` says whether the tracker
/// counts as public; `None` decides it from the address the first request
/// reached (a test names it, having no public tracker to reach).
fn follow(url: &str, timeout: Duration, cap: usize, origin_public: Option<bool>) -> Result<Response, TrackerError> {
    let mut current = url.to_string();
    // Where the first request went decides where a redirect may lead: a
    // tracker on the internet may not send this client to an address on its
    // own machine or network, where it would reach services the tracker
    // cannot (a router's admin page, a local RPC port).
    let mut public_only = false;
    for hop in 0..=MAX_REDIRECTS {
        let (response, peer) = get_once(&current, timeout, cap, public_only)?;
        if hop == 0 {
            public_only = origin_public.unwrap_or_else(|| is_public(peer.ip()));
        }
        // Only a redirect is followed; anything else is the answer.
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let Some(location) = response.location.clone() else {
            // A redirect without a Location is not followable.
            return Ok(response);
        };
        let next = resolve_location(&current, &location)?;
        // A redirect may not drop TLS: the announce carries the info hash and
        // the passkey a private tracker puts in its URL.
        if drops_tls(&current, &next) {
            return Err(TrackerError::Malformed("redirect from https to http refused"));
        }
        current = next;
    }
    Err(TrackerError::Malformed("too many redirects"))
}

/// Turn a `Location` header into an absolute URL, resolving a relative one
/// against the URL it came from.
fn resolve_location(base: &str, location: &str) -> Result<String, TrackerError> {
    if location.split_once("://").is_some_and(|(s, _)| s.bytes().all(|b| b.is_ascii_alphabetic())) {
        return Ok(location.to_string());
    }
    let parsed = Url::parse(base)?;
    if location.starts_with("//") {
        return Ok(format!("{}:{location}", parsed.scheme));
    }
    let origin = format!("{}://{}", parsed.scheme, host_header(&parsed));
    let path = parsed.target.split('?').next().unwrap_or("/");
    if location.starts_with('/') {
        Ok(format!("{origin}{location}"))
    } else if location.starts_with('?') {
        Ok(format!("{origin}{path}{location}"))
    } else {
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        Ok(format!("{origin}{dir}/{location}"))
    }
}

/// One request/response exchange, with no redirect handling. With
/// `public_only`, only public addresses are connected to, whatever the name
/// resolves to. Returns the response and the address it came from.
fn get_once(url: &str, timeout: Duration, cap: usize, public_only: bool) -> Result<(Response, std::net::SocketAddr), TrackerError> {
    let parsed = Url::parse(url)?;
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return Err(TrackerError::UnsupportedScheme(parsed.scheme));
    }

    // The request line carries the path, not the absolute URL: the absolute
    // form is the proxy style and some trackers answer it with 400.
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {USER_AGENT}/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        parsed.target,
        host_header(&parsed),
        underpass_version::DATE
    );

    // The connect is bounded too: a tracker that drops SYNs held a plain
    // connect for the operating system's own timeout, about 21 s on Windows.
    // Each resolved address is tried in turn, as a plain connect does.
    let mut last_error = None;
    let mut connected = None;
    for addr in underpass_net::stack().resolve(&parsed.host, parsed.port)
        .map_err(TrackerError::Io)?
    {
        if public_only && !is_public(addr.ip()) {
            last_error = Some(std::io::Error::other(format!(
                "a redirect from a public tracker to {} was refused",
                addr.ip()
            )));
            continue;
        }
        match underpass_net::stack().connect(addr,timeout) {
            Ok(stream) => {
                connected = Some((stream, addr));
                break;
            }
            Err(e) => last_error = Some(e),
        }
    }
    let (mut stream, peer) = match (connected, last_error) {
        (Some(connected), _) => connected,
        (None, Some(e)) => return Err(TrackerError::Io(e)),
        (None, None) => return Err(TrackerError::BadUrl(url.to_string())),
    };
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    if parsed.scheme == "https" {
        static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
        let config = TLS.get_or_init(|| {
            let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth())
        });
        let server = rustls::pki_types::ServerName::try_from(parsed.host)
            .map_err(|_| TrackerError::Malformed("invalid TLS server name"))?;
        let tls = rustls::ClientConnection::new(config.clone(), server)
            .map_err(std::io::Error::other)?;
        exchange(rustls::StreamOwned::new(tls, stream), &request, cap).map(|r| (r, peer))
    } else {
        exchange(stream, &request, cap).map(|r| (r, peer))
    }
}

/// Whether a redirect from `from` to `to` leaves TLS behind.
fn drops_tls(from: &str, to: &str) -> bool {
    let https = |url: &str| url.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("https:"));
    https(from) && !https(to)
}

/// Whether `ip` is on the internet: not loopback, private (RFC 1918, IPv6
/// unique-local), link-local, shared (CGNAT), unspecified or multicast.
fn is_public(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (a == 100 && (64..128).contains(&b)))
        }
        std::net::IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

fn exchange(mut stream: impl Read + Write, request: &str, cap: usize) -> Result<Response, TrackerError> {
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    read_response(&mut stream, cap)
}

/// The `Host` header value, with the port only when it is not the default.
fn host_header(url: &Url) -> String {
    let default = matches!((url.scheme.as_str(), url.port), ("http", 80) | ("https", 443));
    if default {
        url.host.clone()
    } else {
        format!("{}:{}", url.host, url.port)
    }
}

/// Read a whole HTTP response, enforcing the size cap.
fn read_response(
    stream: &mut impl Read,
    cap: usize,
) -> Result<Response, TrackerError> {
    // Read until the headers end, then exactly as much body as promised.
    let mut raw = Vec::with_capacity(2048);
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > 32 * 1024 {
            return Err(TrackerError::Malformed("headers too long"));
        }
        let n = stream.read(&mut chunk).map_err(TrackerError::Io)?;
        if n == 0 {
            return Err(TrackerError::Malformed("the connection closed before the headers"));
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let body_start = head_end + 4;
    let mut body = raw[body_start..].to_vec();

    // Find the headers we care about.
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut encoding: Option<String> = None;
    let mut location: Option<String> = None;
    let mut status = 0u16;
    for (i, line) in head.split("\r\n").enumerate() {
        if i == 0 {
            status = line
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse().ok())
                .ok_or(TrackerError::Malformed("no status code"))?;
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = v.trim().parse().ok(),
            "transfer-encoding" if v.to_ascii_lowercase().contains("chunked") => chunked = true,
            "content-encoding" => encoding = Some(v.trim().to_ascii_lowercase()),
            "location" => location = Some(v.trim().to_string()),
            _ => {}
        }
    }

    // Read the rest of the body. Many trackers send the peer list after the
    // headers, with no Content-Length, or as a chunked body that does not fit
    // in the first read. Stopping at the headers yields an empty bencode body,
    // the announce is treated as a failure, and no peer is ever dialled.
    if chunked {
        loop {
            match decode_chunked(&body, cap) {
                Ok(decoded) => {
                    body = decoded;
                    break;
                }
                Err(TrackerError::Malformed("chunked body is truncated"))
                | Err(TrackerError::Malformed("chunked body has no length line")) => {
                    let n = stream.read(&mut chunk).map_err(TrackerError::Io)?;
                    if n == 0 {
                        return Err(TrackerError::Malformed("chunked body is truncated"));
                    }
                    body.extend_from_slice(&chunk[..n]);
                    if body.len() > cap {
                        return Err(TrackerError::TooLarge);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    } else if let Some(len) = content_length {
        if len > cap {
            return Err(TrackerError::TooLarge);
        }
        while body.len() < len {
            let n = stream.read(&mut chunk).map_err(TrackerError::Io)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() > cap {
                return Err(TrackerError::TooLarge);
            }
        }
        body.truncate(len);
    } else {
        // Connection: close, no length: the body is everything until EOF.
        loop {
            let n = stream.read(&mut chunk).map_err(TrackerError::Io)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() > cap {
                return Err(TrackerError::TooLarge);
            }
        }
    }
    if body.len() > cap {
        return Err(TrackerError::TooLarge);
    }

    // Undo the content encoding, if any.
    match encoding.as_deref() {
        Some("gzip") | Some("x-gzip") => {
            body = gunzip(&body, cap)?;
        }
        Some("deflate") => {
            body = inflate(&body, cap)?;
        }
        Some("identity") | None => {}
        Some(other) => return Err(TrackerError::Decode(
            Box::leak(format!("unsupported content-encoding {other}").into_boxed_str()),
        )),
    }

    Ok(Response {
        status,
        body,
        location,
    })
}

/// Reassemble a `Transfer-Encoding: chunked` body.
fn decode_chunked(raw: &[u8], cap: usize) -> Result<Vec<u8>, TrackerError> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    loop {
        // Each chunk starts with a hex length on its own line.
        let Some(eol) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err(TrackerError::Malformed("chunked body has no length line"));
        };
        let len_text = String::from_utf8_lossy(&raw[pos..pos + eol]);
        let len_text = len_text.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(len_text, 16) else {
            return Err(TrackerError::Malformed("chunked length is not hex"));
        };
        pos += eol + 2;
        if len == 0 {
            break; // the terminating chunk
        }
        if len > raw.len() - pos {
            return Err(TrackerError::Malformed("chunked body is truncated"));
        }
        out.extend_from_slice(&raw[pos..pos + len]);
        pos += len;
        // Skip the CRLF that ends the chunk data.
        if raw.len() >= pos + 2 && &raw[pos..pos + 2] == b"\r\n" {
            pos += 2;
        }
        if out.len() > cap {
            return Err(TrackerError::TooLarge);
        }
    }
    Ok(out)
}

/// Decompress a gzip body.
///
/// `flate2` is not a dependency, so this is a self-contained inflate for the
/// fixed-Huffman case plus stored blocks, which is what trackers actually
/// emit. Anything else is reported as unsupported rather than silently
/// producing rubbish.
fn gunzip(data: &[u8], cap: usize) -> Result<Vec<u8>, TrackerError> {
    // The gzip header is 10 bytes: magic, method, flags, mtime, xfl, os.
    if data.len() < 18 || data[0] != 0x1F || data[1] != 0x8B {
        return Err(TrackerError::Decode("not a gzip stream"));
    }
    if data[2] != 8 {
        return Err(TrackerError::Decode("unsupported gzip compression method"));
    }
    let flags = data[3];
    let mut pos = 10usize;
    if flags & 0x04 != 0 {
        // FEXTRA
        if pos + 2 > data.len() {
            return Err(TrackerError::Decode("truncated gzip extra field"));
        }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    if flags & 0x08 != 0 {
        // FNAME
        while pos < data.len() && data[pos] != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flags & 0x10 != 0 {
        // FCOMMENT
        while pos < data.len() && data[pos] != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flags & 0x02 != 0 {
        pos += 2; // FHCRC
    }
    // The raw deflate data runs to 8 bytes before the trailing CRC and size.
    // A header whose fields run into that trailer is truncated: slicing past
    // it panicked on a hostile body.
    let end = data.len().saturating_sub(8);
    if pos >= end {
        return Err(TrackerError::Decode("truncated gzip stream"));
    }
    inflate(&data[pos..end], cap)
}

/// Inflate a raw deflate stream.
fn inflate(data: &[u8], cap: usize) -> Result<Vec<u8>, TrackerError> {
    // A zlib header precedes a wrapped deflate stream.
    let data = if data.len() >= 2 && data[0] & 0x0F == 8 {
        &data[2..]
    } else {
        data
    };
    let mut b = BitReader::new(data);
    let mut out = Vec::new();

    loop {
        let final_block = b.bits(1)? == 1;
        let btype = b.bits(2)?;
        match btype {
            0 => {
                // Stored: discard the remaining bits of the current byte.
                b.byte_align();
                let len = b.bits(16)? as usize;
                let _nlen = b.bits(16)?;
                if len > cap - out.len() {
                    return Err(TrackerError::TooLarge);
                }
                for _ in 0..len {
                    out.push(b.byte()?);
                }
            }
            1 => {
                // Fixed Huffman.
                let (lit, dist) = fixed_tables();
                inflate_block(&mut b, &lit, &dist, &mut out, cap)?;
            }
            2 => {
                // Dynamic Huffman.
                let (lit, dist) = dynamic_tables(&mut b)?;
                inflate_block(&mut b, &lit, &dist, &mut out, cap)?;
            }
            _ => return Err(TrackerError::Decode("invalid deflate block type")),
        }
        if final_block {
            break;
        }
        if out.len() > cap {
            return Err(TrackerError::TooLarge);
        }
    }
    Ok(out)
}

/// A canonical Huffman decoding table.
struct Huffman {
    /// counts[n] is how many codes have length n; symbols is ordered by code.
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Self {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let mut offsets = [0u16; 16];
        for i in 1..16 {
            offsets[i] = offsets[i - 1] + counts[i - 1];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[offsets[l as usize] as usize] = sym as u16;
                offsets[l as usize] += 1;
            }
        }
        Self { counts, symbols }
    }

    /// Decode one symbol, reading bits least-significant-bit first as DEFLATE
    /// requires.
    fn decode(&self, b: &mut BitReader<'_>) -> Result<u16, TrackerError> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..16 {
            code |= b.bits(1)? as i32;
            let count = self.counts[len] as i32;
            if code - first < count {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(TrackerError::Decode("invalid huffman code"))
    }
}

/// A least-significant-bit-first bit reader, as DEFLATE uses.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    acc: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit: 0,
            acc: 0,
        }
    }

    fn bits(&mut self, n: u32) -> Result<u32, TrackerError> {
        if n == 0 {
            return Ok(0);
        }
        while self.bit < n {
            let byte = *self.data.get(self.pos).ok_or(TrackerError::Decode("out of data"))?;
            self.acc |= (byte as u32) << self.bit;
            self.pos += 1;
            self.bit += 8;
        }
        // The low `n` bits of the accumulator, least significant first.
        let value = self.acc & ((1u32 << n) - 1);
        self.acc >>= n;
        self.bit -= n;
        Ok(value)
    }

    /// Discard the bits remaining in the current byte, as a stored block
    /// requires before its length.
    fn byte_align(&mut self) {
        // The buffer holds whole bytes starting at `pos`, so the unread part
        // of the current byte is simply the accumulator.
        self.acc = 0;
        self.bit = 0;
    }

    fn byte(&mut self) -> Result<u8, TrackerError> {
        if self.bit >= 8 {
            let v = (self.acc & 0xFF) as u8;
            self.acc >>= 8;
            self.bit -= 8;
            return Ok(v);
        }
        let b = *self.data.get(self.pos).ok_or(TrackerError::Decode("out of data"))?;
        self.pos += 1;
        Ok(b)
    }
}

/// The length and distance tables DEFLATE uses.
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// The fixed Huffman tables from RFC 1951.
fn fixed_tables() -> (Huffman, Huffman) {
    let mut lit_lengths = [0u8; 288];
    for (i, slot) in lit_lengths.iter_mut().enumerate() {
        *slot = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let dist_lengths = [5u8; 30];
    (Huffman::new(&lit_lengths), Huffman::new(&dist_lengths))
}

/// Read the dynamic Huffman tables from a block header.
fn dynamic_tables(b: &mut BitReader<'_>) -> Result<(Huffman, Huffman), TrackerError> {
    let hlit = b.bits(5)? as usize + 257;
    let hdist = b.bits(5)? as usize + 1;
    let hclen = b.bits(4)? as usize + 4;
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut code_lengths = [0u8; 19];
    for &idx in ORDER.iter().take(hclen) {
        code_lengths[idx] = b.bits(3)? as u8;
    }
    let code_huff = Huffman::new(&code_lengths);

    let mut lengths = vec![0u8; hlit + hdist];
    let mut i = 0;
    while i < lengths.len() {
        let sym = code_huff.decode(b)?;
        match sym {
            0..=15 => {
                lengths[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err(TrackerError::Decode("a repeat with nothing to repeat"));
                }
                let prev = lengths[i - 1];
                let repeat = 3 + b.bits(2)? as usize;
                for _ in 0..repeat {
                    if i >= lengths.len() {
                        return Err(TrackerError::Decode("a repeat overruns the table"));
                    }
                    lengths[i] = prev;
                    i += 1;
                }
            }
            17 => {
                i += 3 + b.bits(3)? as usize;
            }
            18 => {
                i += 11 + b.bits(7)? as usize;
            }
            _ => return Err(TrackerError::Decode("invalid code-length symbol")),
        }
    }
    if i > lengths.len() {
        return Err(TrackerError::Decode("the code lengths overrun the table"));
    }
    Ok((
        Huffman::new(&lengths[..hlit]),
        Huffman::new(&lengths[hlit..]),
    ))
}

/// Decode one block against the given tables.
fn inflate_block(
    b: &mut BitReader<'_>,
    lit: &Huffman,
    dist: &Huffman,
    out: &mut Vec<u8>,
    cap: usize,
) -> Result<(), TrackerError> {
    loop {
        let sym = lit.decode(b)?;
        match sym {
            0..=255 => out.push(sym as u8),
            256 => return Ok(()), // end of block
            257..=285 => {
                let idx = sym as usize - 257;
                let length =
                    LENGTH_BASE[idx] as usize + b.bits(LENGTH_EXTRA[idx] as u32)? as usize;
                let dsym = dist.decode(b)? as usize;
                if dsym >= DIST_BASE.len() {
                    return Err(TrackerError::Decode("distance symbol out of range"));
                }
                let distance =
                    DIST_BASE[dsym] as usize + b.bits(DIST_EXTRA[dsym] as u32)? as usize;
                if distance > out.len() {
                    return Err(TrackerError::Decode("the distance points before the output"));
                }
                // A copy may overlap, so it is done byte by byte.
                let start = out.len() - distance;
                for k in 0..length {
                    let byte = out[start + k];
                    out.push(byte);
                    if out.len() > cap {
                        return Err(TrackerError::TooLarge);
                    }
                }
            }
            _ => return Err(TrackerError::Decode("invalid literal/length symbol")),
        }
        if out.len() > cap {
            return Err(TrackerError::TooLarge);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_is_split_into_its_parts() {
        let u = Url::parse("http://tracker.example:6969/announce?info_hash=ab").unwrap();
        assert_eq!(u.scheme, "http");
        assert_eq!(u.host, "tracker.example");
        assert_eq!(u.port, 6969);
        assert_eq!(u.target, "/announce?info_hash=ab");
    }

    #[test]
    fn a_url_without_a_port_uses_the_scheme_default() {
        assert_eq!(Url::parse("http://t.example/announce").unwrap().port, 80);
        assert_eq!(Url::parse("https://t.example/announce").unwrap().port, 443);
    }

    #[test]
    fn a_url_without_a_path_gets_a_root() {
        let u = Url::parse("http://t.example").unwrap();
        assert_eq!(u.target, "/");
    }

    #[test]
    fn userinfo_is_stripped_from_the_authority() {
        let u = Url::parse("http://user:pass@t.example:1337/announce").unwrap();
        assert_eq!(u.host, "t.example");
        assert_eq!(u.port, 1337);
    }

    #[test]
    fn a_malformed_url_is_rejected() {
        assert!(matches!(
            Url::parse("not-a-url"),
            Err(TrackerError::BadUrl(_))
        ));
        assert!(Url::parse("http:///announce").is_err());
    }

    #[test]
    fn https_requires_a_tls_tracker_before_sending_the_announce() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut header = [0; 5];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 22, "expected a TLS handshake record");
            let mut hello = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
            stream.read_exact(&mut hello).unwrap();
            assert_eq!(hello[0], 1, "expected ClientHello");
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let result = get_within(&format!("https://{address}/announce"), Duration::from_secs(2));
        server.join().unwrap();
        assert!(matches!(result, Err(TrackerError::Io(_))));
    }

    /// A one-shot HTTP server on loopback answering with `reply`.
    fn answer_once(reply: String) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0; 1024];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        address
    }

    #[test]
    fn a_public_tracker_cannot_redirect_to_a_local_address() {
        let target = answer_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into());
        let tracker = answer_once(format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target}/admin\r\nContent-Length: 0\r\n\r\n"
        ));
        let url = format!("http://{tracker}/announce");
        // As if the tracker were on the internet: the hop to loopback is
        // refused before it connects.
        let refused = follow(&url, Duration::from_secs(2), 1024, Some(true));
        assert!(matches!(refused, Err(TrackerError::Io(ref e)) if e.to_string().contains("refused")), "{refused:?}");
        // A tracker on this machine may redirect on it, as before.
        let tracker = answer_once(format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target}/admin\r\nContent-Length: 0\r\n\r\n"
        ));
        let followed = follow(&format!("http://{tracker}/announce"), Duration::from_secs(2), 1024, None).unwrap();
        assert_eq!(followed.body, b"ok");
    }

    #[test]
    fn a_redirect_may_not_drop_tls() {
        assert!(drops_tls("https://t.example/a", "http://t.example/a"));
        assert!(drops_tls("HTTPS://t.example/a", "udp://t.example/a"));
        assert!(!drops_tls("https://t.example/a", "HTTPS://u.example/a"));
        assert!(!drops_tls("http://t.example/a", "https://t.example/a"));
        assert!(!drops_tls("http://t.example/a", "http://u.example/a"));
    }

    #[test]
    fn local_and_private_addresses_are_not_public() {
        for local in ["127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.1.1", "100.64.0.1", "0.0.0.0",
            "::1", "fd00::1", "fe80::1", "::ffff:192.168.1.1"] {
            assert!(!is_public(local.parse().unwrap()), "{local}");
        }
        for public in ["1.1.1.1", "93.184.216.34", "100.128.0.1", "2606:4700::1111"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn unknown_schemes_are_reported_as_unsupported() {
        let err = get("ftp://t.example/announce").unwrap_err();
        assert!(matches!(err, TrackerError::UnsupportedScheme(_)));
    }

    #[test]
    fn the_host_header_omits_a_default_port() {
        let plain = Url::parse("http://t.example/a").unwrap();
        assert_eq!(host_header(&plain), "t.example");
        assert_eq!(host_header(&Url::parse("https://t.example/a").unwrap()), "t.example");
        let ported = Url::parse("http://t.example:6969/a").unwrap();
        assert_eq!(host_header(&ported), "t.example:6969");
    }

    #[test]
    fn a_stored_deflate_block_is_inflated() {
        // A single stored (uncompressed) deflate block. The first byte carries
        // the 3-bit header: BFINAL=1, BTYPE=00, then 5 padding bits. A stored
        // block then starts at the next byte boundary, so the length follows
        // immediately.
        let payload = b"d8:completei5e";
        let len = payload.len() as u16;
        let mut raw = vec![0x01]; // final block, stored type
        raw.extend_from_slice(&len.to_le_bytes());
        raw.extend_from_slice(&(!len).to_le_bytes());
        raw.extend_from_slice(payload);
        assert_eq!(inflate(&raw, MAX_RESPONSE_BYTES).unwrap(), payload.to_vec());
    }

    #[test]
    fn a_fixed_huffman_block_is_inflated() {
        // Reference bytes produced by zlib for the input "5:peers" at maximum
        // compression, raw deflate. Using a real encoder's output is the point:
        // a hand-rolled bit pattern would only prove the decoder agrees with
        // itself.
        let raw = [0x33, 0xb5, 0x2a, 0x48, 0x4d, 0x2d, 0x2a, 0x06, 0x00];
        assert_eq!(inflate(&raw, MAX_RESPONSE_BYTES).unwrap(), b"5:peers".to_vec());
    }

    #[test]
    fn a_gzip_stream_is_inflated() {
        // The same payload wrapped as gzip, again from zlib.
        let gz = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x0a, 0x33, 0xb5, 0x2a, 0x48,
            0x4d, 0x2d, 0x2a, 0x06, 0x00, 0x87, 0xa4, 0xe5, 0xad, 0x07, 0x00, 0x00, 0x00,
        ];
        assert_eq!(gunzip(&gz, MAX_RESPONSE_BYTES).unwrap(), b"5:peers".to_vec());
    }

    #[test]
    fn a_zlib_wrapped_deflate_stream_is_inflated() {
        // A zlib header, as a tracker sending `Content-Encoding: deflate` may
        // use, must be skipped rather than treated as data.
        let zlib = [
            0x78, 0xda, 0x33, 0xb5, 0x2a, 0x48, 0x4d, 0x2d, 0x2a, 0x06, 0x00, 0x09, 0x20, 0x02,
            0x8f,
        ];
        assert_eq!(inflate(&zlib, MAX_RESPONSE_BYTES).unwrap(), b"5:peers".to_vec());
    }

    #[test]
    fn inflate_rejects_rubbish() {
        assert!(inflate(&[0xFF, 0xFF, 0xFF], MAX_RESPONSE_BYTES).is_err());
    }

    #[test]
    fn gunzip_rejects_a_non_gzip_stream() {
        assert!(gunzip(b"not gzip at all, really not", MAX_RESPONSE_BYTES).is_err());
    }

    #[test]
    fn a_redirect_location_is_made_absolute() {
        // proxyscrape answers http:// with a 301 to https://, which is why
        // following redirects matters for any real HTTP source.
        assert_eq!(
            resolve_location("http://a.example/list", "https://a.example/list2").unwrap(),
            "https://a.example/list2"
        );
        assert_eq!(
            resolve_location("http://a.example/x/list", "/new").unwrap(),
            "http://a.example/new"
        );
        assert_eq!(
            resolve_location("http://a.example/x/list", "other").unwrap(),
            "http://a.example/x/other"
        );
    }

    #[test]
    fn a_response_carries_its_location_header() {
        // A redirect must expose where it points, or it cannot be followed.
        let r = Response { status: 301, body: Vec::new(), location: Some("/x".into()) };
        assert_eq!(r.location.as_deref(), Some("/x"));
    }

    #[test]
    fn a_chunked_body_is_reassembled() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"5\r\nhello\r\n");
        raw.extend_from_slice(b"6\r\n world\r\n");
        raw.extend_from_slice(b"0\r\n\r\n");
        assert_eq!(decode_chunked(&raw, MAX_RESPONSE_BYTES).unwrap(), b"hello world".to_vec());
    }

    #[test]
    fn a_chunked_body_with_no_terminator_is_rejected() {
        assert!(decode_chunked(b"5\r\nhello\r\n", MAX_RESPONSE_BYTES).is_err());
    }
}
