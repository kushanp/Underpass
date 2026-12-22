//! The loopback HTTP RPC server (FR-57, FR-58, FR-59, NFR-31, NFR-32).
//!
//! A hand-written HTTP/1.1 server rather than a framework: the surface is a
//! handful of loopback endpoints, and a framework would add connection-pool
//! state, header machinery, and a thread pool the memory budget cannot spare
//! (C-2, D-11).
//!
//! Every request must satisfy four checks before anything is parsed:
//! 1. the peer address is loopback (FR-59),
//! 2. the `Host` header is loopback (NFR-32),
//! 3. the token header matches, in constant time (FR-58),
//! 4. the rate budget allows it (FR-59).

use crate::auth::{RateLimiter, Secret};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The default port (IF-1, Q-4).
pub const DEFAULT_PORT: u16 = 24680;
/// The largest request body accepted (IF-1, D-11).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
/// The largest request head (method line plus headers) accepted.
const MAX_HEAD_BYTES: usize = 8 * 1024;
/// How long a connection may take to deliver its request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The header carrying the token (FR-58).
pub const TOKEN_HEADER: &str = "x-rtoken";

/// A parsed request, once it has passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// The path with any query string removed.
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// A response to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
    /// `true` when the connection should close after this response.
    pub close: bool,
}

impl Response {
    pub fn ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            close: true,
        }
    }

    pub fn status(code: u16, body: impl Into<String>) -> Self {
        Self {
            status: code,
            body: body.into(),
            close: true,
        }
    }

    /// The status line and headers for this response.
    pub fn to_wire(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            404 => "Not Found",
            405 => "Method Not Allowed",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Unknown",
        };
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            reason,
            self.body.len()
        )
        .into_bytes();
        out.extend_from_slice(self.body.as_bytes());
        out
    }
}

/// Why a request was refused, for the log (FR-50).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotLoopback,
    BadHost,
    NoToken,
    BadToken,
    RateLimited,
    Malformed,
    TooLarge,
}

impl Refusal {
    /// The HTTP status a refusal maps to.
    pub fn status(self) -> u16 {
        match self {
            // A non-loopback peer is not told why: 403 reveals the service
            // exists to a scanner.
            Refusal::NotLoopback | Refusal::BadHost => 403,
            Refusal::NoToken | Refusal::BadToken => 401,
            Refusal::RateLimited => 429,
            Refusal::Malformed | Refusal::TooLarge => 400,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Refusal::NotLoopback => "peer is not loopback",
            Refusal::BadHost => "host header is not loopback",
            Refusal::NoToken => "no token supplied",
            Refusal::BadToken => "token does not match",
            Refusal::RateLimited => "rate limit exceeded",
            Refusal::Malformed => "malformed request",
            Refusal::TooLarge => "request is too large",
        }
    }
}

/// What the server needs the client to do with a request.
///
/// The server itself holds no torrent state; it turns a request into a
/// [`RpcAction`] and the engine carries it out, so the RPC layer never shares
/// mutable state with the engine (FR-42, D-11).
pub type Handler = Arc<dyn Fn(Request) -> Response + Send + Sync>;

/// The running server's counters, for the status bar (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RpcStats {
    pub requests: u64,
    pub refused: u64,
    pub by_reason: [u64; 7],
}

/// The RPC server, bound to loopback.
pub struct RpcServer {
    listener: TcpListener,
    secret: Arc<Secret>,
    limiter: Arc<RateLimiter>,
    handler: Handler,
    requests: AtomicU64,
    refused: AtomicU64,
    by_reason: Mutex<[u64; 7]>,
    /// Set once the socket is closed, so the accept loop can stop.
    running: Arc<AtomicU64>,
}

impl RpcServer {
    /// Bind to `port` on loopback.
    ///
    /// Binding to `127.0.0.1` rather than `0.0.0.0` is the point: an RPC
    /// endpoint must not be reachable from the network (C-8, NFR-32).
    pub fn bind(port: u16, secret: Arc<Secret>, handler: Handler) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        Ok(Self {
            listener,
            secret,
            limiter: Arc::new(RateLimiter::new()),
            handler,
            requests: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            by_reason: Mutex::new([0; 7]),
            running: Arc::new(AtomicU64::new(1)),
        })
    }

    /// The port actually bound, which matters when 0 was requested.
    pub fn port(&self) -> u16 {
        self.listener.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    pub fn stats(&self) -> RpcStats {
        let by_reason = *self.by_reason.lock().expect("the rpc stats lock");
        RpcStats {
            requests: self.requests.load(Ordering::Relaxed),
            refused: self.refused.load(Ordering::Relaxed),
            by_reason,
        }
    }

    /// A handle that stops the accept loop.
    pub fn stop_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.running)
    }

    /// Accept connections until stopped.
    ///
    /// This runs on the engine thread's runtime, so it must not block: each
    /// connection is handled inline, which is safe because the only client is
    /// loopback and the rate limiter bounds how much work arrives.
    pub fn serve(self) {
        // The listener is non-blocking so the accept loop can notice the stop
        // flag between connections. Each accepted connection is set back to
        // blocking, because the read path blocks until a request arrives; a
        // non-blocking read would return empty and abort the connection.
        let _ = self.listener.set_nonblocking(true);
        while self.running.load(Ordering::Relaxed) == 1 {
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    // Blocking reads for this connection, with a timeout so a
                    // silent client cannot hold the server.
                    let _ = stream.set_nonblocking(false);
                    self.handle_connection(stream, peer);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    // A transient accept failure should not spin the CPU.
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    /// Read, check, and answer one request.
    pub fn handle_connection(&self, mut stream: TcpStream, peer: SocketAddr) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        // One deadline for the whole request: a client that trickles bytes
        // cannot hold the connection past it.
        let deadline = std::time::Instant::now() + READ_TIMEOUT;
        let _ = stream.set_write_timeout(Some(READ_TIMEOUT));

        // Check 1: the peer must be loopback (FR-59).
        if !is_loopback(peer.ip()) {
            self.note(Refusal::NotLoopback);
            let _ = write_response(&mut stream, &Response::status(403, "{\"error\":\"forbidden\"}"));
            return;
        }

        // The head is read and checked (host, token, declared size) before
        // a byte of the body is read, so an unauthenticated client cannot
        // make the server read a body at all.
        let request = read_head(&mut stream, deadline).and_then(|(mut buf, head_end)| {
            let head = self.check_head(&buf[..head_end])?;
            buf.drain(..head_end + 4);
            let body = read_body(&mut stream, buf, head.content_length, deadline)?;
            Ok(head.with_body(body))
        });
        let request = match request {
            Ok(request) => request,
            Err(why) => {
                self.note(why);
                let body = match why {
                    Refusal::TooLarge => "{\"error\":\"too large\"}",
                    Refusal::Malformed => "{\"error\":\"malformed\"}",
                    _ => "{\"error\":\"unauthorized\"}",
                };
                let _ = write_response(&mut stream, &Response::status(why.status(), body));
                return;
            }
        };

        // Check 4: the rate budget (FR-59).
        if !self.limiter.allow() {
            self.note(Refusal::RateLimited);
            let _ = write_response(&mut stream, &Response::status(429, "{\"error\":\"rate limited\"}"));
            return;
        }

        let response = (self.handler)(request);
        let _ = write_response(&mut stream, &response);
    }

    /// Apply the host, token, and shape checks to a raw request.
    ///
    /// Returns the parsed request, or the reason it was refused.
    pub fn check(&self, raw: &[u8]) -> (Option<Request>, Option<Refusal>) {
        let Some(head_end) = find_head_end(raw) else {
            return (None, Some(Refusal::Malformed));
        };
        let checked = self.check_head(&raw[..head_end]).and_then(|head| {
            let body = &raw[head_end + 4..];
            if body.len() > MAX_BODY_BYTES {
                return Err(Refusal::TooLarge);
            }
            let body = String::from_utf8(body.to_vec()).map_err(|_| Refusal::Malformed)?;
            Ok(head.with_body(body))
        });
        match checked {
            Ok(request) => (Some(request), None),
            Err(why) => (None, Some(why)),
        }
    }

    /// Check a request head: its shape, the `Host` header, the token and the
    /// declared body size. Nothing here needs the body.
    pub fn check_head(&self, head: &[u8]) -> Result<Head, Refusal> {
        let text = std::str::from_utf8(head).map_err(|_| Refusal::Malformed)?;
        let mut lines = text.split("\r\n");
        let request_line = lines.next().ok_or(Refusal::Malformed)?;
        let mut parts = request_line.split(' ');
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        if method.is_empty() || target.is_empty() {
            return Err(Refusal::Malformed);
        }
        let path = target.split('?').next().unwrap_or("").to_string();

        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let name = k.trim().to_ascii_lowercase();
                // A repeated Host, token or length is ambiguous: refused,
                // rather than one copy checked and another used.
                if headers.insert(name.clone(), v.trim().to_string()).is_some()
                    && matches!(name.as_str(), "host" | "content-length" | TOKEN_HEADER)
                {
                    return Err(Refusal::Malformed);
                }
            }
        }

        // Check 2: the Host header must be loopback (NFR-32).
        match headers.get("host") {
            Some(host) if host_is_loopback(host) => {}
            _ => return Err(Refusal::BadHost),
        }

        // Check 3: the token, compared in constant time (FR-58, NFR-31).
        match headers.get(TOKEN_HEADER) {
            None => return Err(Refusal::NoToken),
            Some(token) if !self.secret.verify(token) => return Err(Refusal::BadToken),
            Some(_) => {}
        }

        let content_length = match headers.get("content-length") {
            None => 0,
            Some(value) => value.parse::<usize>().map_err(|_| Refusal::Malformed)?,
        };
        if content_length > MAX_BODY_BYTES {
            return Err(Refusal::TooLarge);
        }
        Ok(Head {
            method,
            path,
            headers,
            content_length,
        })
    }

    fn note(&self, why: Refusal) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut counts) = self.by_reason.lock() {
            let idx = match why {
                Refusal::NotLoopback => 0,
                Refusal::BadHost => 1,
                Refusal::NoToken => 2,
                Refusal::BadToken => 3,
                Refusal::RateLimited => 4,
                Refusal::Malformed => 5,
                Refusal::TooLarge => 6,
            };
            counts[idx] += 1;
        }
    }
}

/// True when the address is a loopback address (FR-59).
pub fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

/// True when a `Host` header names a loopback address (NFR-32).
///
/// A host header of `127.0.0.1`, `[::1]`, or `localhost` is accepted; anything
/// else is refused, which is what stops a DNS-rebinding attempt.
pub fn host_is_loopback(host: &str) -> bool {
    // Strip an optional port.
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    };
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match name.parse::<IpAddr>() {
        Ok(ip) => is_loopback(ip),
        Err(_) => false,
    }
}

/// A checked request head, waiting for its body.
#[derive(Debug)]
pub struct Head {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    content_length: usize,
}

impl Head {
    fn with_body(self, body: String) -> Request {
        Request {
            method: self.method,
            path: self.path,
            headers: self.headers,
            body,
        }
    }
}

/// Read once from `stream`, waiting no later than `deadline`.
fn read_by(stream: &mut TcpStream, buf: &mut [u8], deadline: std::time::Instant) -> Result<usize, Refusal> {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if left.is_zero() {
        return Err(Refusal::Malformed);
    }
    stream.set_read_timeout(Some(left)).map_err(|_| Refusal::Malformed)?;
    stream.read(buf).map_err(|_| Refusal::Malformed)
}

/// Read up to the end of the request head. Returns what was read, which
/// may run into the body, and where the head ends.
fn read_head(stream: &mut TcpStream, deadline: std::time::Instant) -> Result<(Vec<u8>, usize), Refusal> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_head_end(&buf) {
            return Ok((buf, pos));
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(Refusal::TooLarge);
        }
        let n = read_by(stream, &mut chunk, deadline)?;
        if n == 0 {
            return Err(Refusal::Malformed);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Read the rest of a body of `length` bytes, `body` being what came with
/// the head.
fn read_body(stream: &mut TcpStream, mut body: Vec<u8>, length: usize, deadline: std::time::Instant) -> Result<String, Refusal> {
    let mut chunk = [0u8; 1024];
    while body.len() < length {
        let n = read_by(stream, &mut chunk, deadline)?;
        if n == 0 {
            return Err(Refusal::Malformed);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    if body.len() > length {
        // More than the head declared: not a request this server reads.
        return Err(Refusal::Malformed);
    }
    String::from_utf8(body).map_err(|_| Refusal::Malformed)
}

/// The offset of the blank line that ends the request head.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    stream.write_all(&response.to_wire())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> RpcServer {
        RpcServer::bind(
            0,
            Arc::new(Secret::generate().expect("OS random source")),
            Arc::new(|_r| Response::ok("{}")),
        )
        .expect("the server binds")
    }

    #[test]
    fn a_valid_request_passes_every_check() {
        let s = server();
        let token = s.secret.plaintext().to_string();
        let raw = format!(
            "GET /rpc/torrents HTTP/1.1\r\nHost: 127.0.0.1:24680\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: 0\r\n\r\n"
        );
        let (req, refused) = s.check(raw.as_bytes());
        assert!(refused.is_none(), "no refusal: {refused:?}");
        let req = req.expect("a request");
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/rpc/torrents");
        assert_eq!(req.body, "");
    }

    #[test]
    fn a_missing_token_is_refused() {
        let s = server();
        let raw = "GET /rpc/torrents HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n";
        let (_, refused) = s.check(raw.as_bytes());
        assert_eq!(refused, Some(Refusal::NoToken));
    }

    #[test]
    fn a_wrong_token_is_refused() {
        let s = server();
        let raw = format!(
            "GET /rpc/torrents HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {}\r\n\r\n",
            "0".repeat(64)
        );
        let (_, refused) = s.check(raw.as_bytes());
        assert_eq!(refused, Some(Refusal::BadToken));
    }

    #[test]
    fn a_non_loopback_host_is_refused() {
        let s = server();
        let token = s.secret.plaintext().to_string();
        for host in ["example.com", "10.0.0.1:80", "0.0.0.0"] {
            let raw = format!(
                "GET / HTTP/1.1\r\nHost: {host}\r\n{TOKEN_HEADER}: {token}\r\n\r\n"
            );
            let (_, refused) = s.check(raw.as_bytes());
            assert_eq!(refused, Some(Refusal::BadHost), "host {host} was accepted");
        }
    }

    #[test]
    fn loopback_hosts_are_accepted() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:24680",
            "localhost",
            "localhost:8080",
            "[::1]",
            "[::1]:24680",
        ] {
            assert!(host_is_loopback(host), "{host} should be loopback");
        }
    }

    #[test]
    fn a_non_loopback_host_looks_like_a_dns_rebind() {
        // A rebinding attack uses a name that resolves to loopback; the Host
        // header must still be checked literally.
        assert!(!host_is_loopback("attacker.example.com"));
        assert!(!host_is_loopback("127.0.0.1.attacker.example"));
    }

    #[test]
    fn a_query_string_is_removed_from_the_path() {
        let s = server();
        let token = s.secret.plaintext().to_string();
        let raw = format!(
            "GET /rpc/torrents?detail=full HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {token}\r\n\r\n"
        );
        let (req, _) = s.check(raw.as_bytes());
        assert_eq!(req.unwrap().path, "/rpc/torrents");
    }

    #[test]
    fn a_body_is_read() {
        let s = server();
        let token = s.secret.plaintext().to_string();
        let body = r#"{"path":"C:\\x.torrent"}"#;
        let raw = format!(
            "POST /rpc/add HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (req, refused) = s.check(raw.as_bytes());
        assert!(refused.is_none());
        let req = req.unwrap();
        assert_eq!(req.method, "POST");
        assert!(req.body.contains("x.torrent"), "the body is present: {}", req.body);
    }

    #[test]
    fn an_oversized_body_is_refused() {
        let s = server();
        let token = s.secret.plaintext().to_string();
        let raw = format!(
            "POST /rpc/add HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let (_, refused) = s.check(raw.as_bytes());
        assert_eq!(refused, Some(Refusal::TooLarge));
    }

    #[test]
    fn a_repeated_host_token_or_length_is_refused() {
        // One copy checked and another used is how a header smuggles past a
        // check; a repeat of any of the three is refused outright.
        let s = server();
        let token = s.secret.plaintext().to_string();
        for extra in ["Host: evil.example", &format!("{TOKEN_HEADER}: {token}"), "Content-Length: 0"] {
            let raw = format!(
                "GET /rpc/torrents HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: 0\r\n{extra}\r\n\r\n"
            );
            assert_eq!(s.check(raw.as_bytes()).1, Some(Refusal::Malformed), "{extra}");
        }
    }

    #[test]
    fn a_length_that_is_not_a_number_is_refused() {
        let s = server();
        let token = s.secret.plaintext().to_string();
        let raw = format!("POST /rpc/add HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: ten\r\n\r\n");
        assert_eq!(s.check(raw.as_bytes()).1, Some(Refusal::Malformed));
    }

    #[test]
    fn a_refusal_maps_to_a_status() {
        assert_eq!(Refusal::NoToken.status(), 401);
        assert_eq!(Refusal::BadToken.status(), 401);
        assert_eq!(Refusal::RateLimited.status(), 429);
        assert_eq!(Refusal::NotLoopback.status(), 403);
        assert_eq!(Refusal::BadHost.status(), 403);
        assert_eq!(Refusal::Malformed.status(), 400);
    }

    #[test]
    fn a_response_renders_as_http() {
        let wire = String::from_utf8(Response::ok("{\"ok\":true}").to_wire()).unwrap();
        assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(wire.contains("Content-Type: application/json"));
        assert!(wire.contains("Content-Length: 11"));
        assert!(wire.ends_with("{\"ok\":true}"));
    }

    #[test]
    fn loopback_addresses_are_recognised() {
        assert!(is_loopback("127.0.0.1".parse().unwrap()));
        assert!(is_loopback("::1".parse().unwrap()));
        assert!(!is_loopback("10.0.0.1".parse().unwrap()));
        assert!(!is_loopback("0.0.0.0".parse().unwrap()));
    }

    #[test]
    fn the_server_binds_loopback_only() {
        let s = server();
        // The bound address is loopback, so the endpoint is unreachable from
        // the network (C-8).
        assert_eq!(s.listener.local_addr().unwrap().ip().to_string(), "127.0.0.1");
    }
}
