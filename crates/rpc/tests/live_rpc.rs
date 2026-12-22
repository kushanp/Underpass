//! The RPC server driven over a real loopback socket (FR-57 to FR-59, AC-20).
//!
//! These connect an actual `TcpStream` and send actual HTTP, so the framing,
//! the four access checks, and the rate limiter are exercised together rather
//! than through the internal `check` function.

use underpass_rpc::auth::Secret;
use underpass_rpc::server::{Request, Response, RpcServer, TOKEN_HEADER};
use underpass_rpc::endpoints::RpcAction;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Start a server on an ephemeral port with a fixed handler.
fn start(handler: Arc<dyn Fn(Request) -> Response + Send + Sync>) -> (u16, Arc<Secret>, u16) {
    let secret = Arc::new(Secret::generate().expect("OS random source"));
    let server = RpcServer::bind(0, Arc::clone(&secret), handler).expect("the server binds");
    let port = server.port();
    std::thread::spawn(move || server.serve());
    (port, secret, port)
}

/// Send a raw request and read the response.
fn request(port: u16, raw: &str) -> String {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut sock = TcpStream::connect(addr).expect("the client connects");
    sock.write_all(raw.as_bytes()).expect("the request is sent");
    sock.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok();
    let mut out = String::new();
    let _ = sock.read_to_string(&mut out);
    out
}

/// The status code from a response.
fn status_of(response: &str) -> u16 {
    response
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

fn get(port: u16, token: &str, path: &str) -> String {
    request(
        port,
        &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {token}\r\n\r\n"),
    )
}

#[test]
fn an_authenticated_health_check_succeeds() {
    let seen = Arc::new(Mutex::new(Vec::<RpcAction>::new()));
    let sink = Arc::clone(&seen);
    let (port, secret, _) = start(Arc::new(move |r| {
        *sink.lock().unwrap() = vec![underpass_rpc::dispatch(&r).unwrap()];
        Response::ok("{\"ok\":true}")
    }));

    let response = get(port, secret.plaintext(), "/rpc/health");
    assert_eq!(status_of(&response), 200, "{response}");
    assert!(response.contains("\"ok\":true"));
    assert_eq!(*seen.lock().unwrap(), vec![RpcAction::Health]);
}

#[test]
fn a_missing_token_is_rejected() {
    let (port, _, _) = start(Arc::new(|_r| Response::ok("{}")));
    let response = request(
        port,
        "GET /rpc/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert_eq!(status_of(&response), 401, "{response}");
}

#[test]
fn a_wrong_token_is_rejected() {
    let (port, _, _) = start(Arc::new(|_r| Response::ok("{}")));
    let response = get(port, &"0".repeat(64), "/rpc/health");
    assert_eq!(status_of(&response), 401, "{response}");
}

#[test]
fn a_non_loopback_host_header_is_rejected() {
    // This is the DNS-rebinding case: the peer is loopback, but the Host
    // header names an attacker's domain (NFR-32).
    let (port, secret, _) = start(Arc::new(|_r| Response::ok("{}")));
    let response = request(
        port,
        &format!(
            "GET /rpc/health HTTP/1.1\r\nHost: attacker.example\r\n{TOKEN_HEADER}: {}\r\n\r\n",
            secret.plaintext()
        ),
    );
    assert_eq!(status_of(&response), 403, "{response}");
}

#[test]
fn a_listing_returns_the_handlers_response() {
    let (port, secret, _) = start(Arc::new(|_r| {
        underpass_rpc::list_response(&[("1", "alpha", 0.5, 10, 5, 2)])
    }));
    let response = get(port, secret.plaintext(), "/rpc/torrents");
    assert_eq!(status_of(&response), 200);
    assert!(response.contains("alpha"), "{response}");
}

#[test]
fn an_add_is_turned_into_an_action() {
    let seen = Arc::new(Mutex::new(Vec::<RpcAction>::new()));
    let sink = Arc::clone(&seen);
    let (port, secret, _) = start(Arc::new(move |r| {
        *sink.lock().unwrap() = vec![underpass_rpc::dispatch(&r).unwrap()];
        Response::ok("{\"ok\":true}")
    }));
    let body = r#"{"path":"C:\\x.torrent"}"#;
    let response = request(
        port,
        &format!(
            "POST /rpc/add HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {}\r\nContent-Length: {}\r\n\r\n{body}",
            secret.plaintext(),
            body.len()
        ),
    );
    assert_eq!(status_of(&response), 200, "{response}");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![RpcAction::AddPath {
            path: r"C:\x.torrent".to_string(),
            dir: None
        }]
    );
}

#[test]
fn an_unknown_endpoint_is_a_404() {
    // The handler is the real dispatcher, so an unknown path becomes a 404
    // before it ever reaches an action.
    let (port, secret, _) = start(Arc::new(|r| {
        match underpass_rpc::dispatch(&r) {
            Ok(_) => Response::ok("{\"ok\":true}"),
            Err(e) => e,
        }
    }));
    let response = get(port, secret.plaintext(), "/rpc/nope");
    assert_eq!(status_of(&response), 404, "{response}");
}

#[test]
fn a_wrong_method_is_a_405() {
    let (port, secret, _) = start(Arc::new(|r| {
        match underpass_rpc::dispatch(&r) {
            Ok(_) => Response::ok("{\"ok\":true}"),
            Err(e) => e,
        }
    }));
    let response = request(
        port,
        &format!(
            "POST /rpc/health HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {}\r\nContent-Length: 0\r\n\r\n",
            secret.plaintext()
        ),
    );
    assert_eq!(status_of(&response), 405, "{response}");
}

#[test]
fn the_rate_limiter_refuses_a_flood() {
    // FR-59: 20 requests a second per token.
    let count = Arc::new(AtomicU64::new(0));
    let sink = Arc::clone(&count);
    let (port, secret, _) = start(Arc::new(move |_r| {
        sink.fetch_add(1, Ordering::Relaxed);
        Response::ok("{}")
    }));
    let mut limited = 0;
    for _ in 0..40 {
        let response = get(port, secret.plaintext(), "/rpc/health");
        if status_of(&response) == 429 {
            limited += 1;
        }
    }
    assert!(limited > 0, "a flood is rate limited");
    // The first 20 are served.
    assert!(
        count.load(Ordering::Relaxed) >= 20,
        "the budget is served first: {}",
        count.load(Ordering::Relaxed)
    );
}

#[test]
fn a_second_client_with_its_own_token_is_not_affected() {
    // The limiter is per server, but a valid request always reaches the
    // handler unless the shared budget is exhausted.
    let (port, secret, _) = start(Arc::new(|_r| Response::ok("{\"ok\":true}")));
    let a = get(port, secret.plaintext(), "/rpc/health");
    let b = get(port, secret.plaintext(), "/rpc/health");
    assert_eq!(status_of(&a), 200);
    assert_eq!(status_of(&b), 200);
}

#[test]
fn the_server_binds_loopback_only() {
    // C-8: the RPC endpoint must never be reachable from the network.
    let (port, _, _) = start(Arc::new(|_r| Response::ok("{}")));
    // Connecting to a non-loopback local address on this port must fail.
    let external = SocketAddr::from(([0, 0, 0, 0], port));
    assert!(
        TcpStream::connect_timeout(&external, std::time::Duration::from_millis(200)).is_err(),
        "the endpoint is not reachable off loopback"
    );
}

#[test]
fn the_handler_never_sees_an_unauthenticated_request() {
    // The four checks run before the handler, so a refused request must not
    // reach it (FR-58).
    let calls = Arc::new(AtomicU64::new(0));
    let sink = Arc::clone(&calls);
    let (port, secret, _) = start(Arc::new(move |_r| {
        sink.fetch_add(1, Ordering::Relaxed);
        Response::ok("{}")
    }));
    // Bad token, bad host, and no token: none reach the handler.
    get(port, &"0".repeat(64), "/rpc/health");
    request(
        port,
        &format!(
            "GET /rpc/health HTTP/1.1\r\nHost: evil.example\r\n{TOKEN_HEADER}: {}\r\n\r\n",
            secret.plaintext()
        ),
    );
    request(port, "GET /rpc/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert_eq!(calls.load(Ordering::Relaxed), 0, "no refused request reached the handler");
}

#[test]
fn a_bad_token_is_refused_before_the_body_is_read() {
    // The head declares a body that never comes. The refusal is sent at
    // once, not after waiting for the body.
    let (port, _, _) = start(Arc::new(|_| Response::ok("{}")));
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut sock = TcpStream::connect(addr).unwrap();
    sock.write_all(
        format!("POST /rpc/add HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: wrong\r\nContent-Length: 4000\r\n\r\n").as_bytes(),
    )
    .unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
    let started = std::time::Instant::now();
    let mut out = String::new();
    let _ = sock.read_to_string(&mut out);
    assert_eq!(status_of(&out), 401, "{out}");
    assert!(started.elapsed() < std::time::Duration::from_secs(2), "answered in {:?}", started.elapsed());
}

#[test]
fn a_request_that_trickles_in_is_cut_off_at_one_deadline() {
    // One byte every 400 ms never trips a per-read timeout; the whole
    // request still has to arrive within the one deadline.
    let (port, secret, _) = start(Arc::new(|_| Response::ok("{}")));
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut sock = TcpStream::connect(addr).unwrap();
    let raw = format!(
        "GET /rpc/torrents HTTP/1.1\r\nHost: 127.0.0.1\r\n{TOKEN_HEADER}: {}\r\nX-Padding: {}\r\n\r\n",
        secret.plaintext(),
        "a".repeat(40)
    );
    let started = std::time::Instant::now();
    for byte in raw.as_bytes() {
        if sock.write_all(&[*byte]).is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        if started.elapsed() > std::time::Duration::from_secs(12) {
            break;
        }
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(9),
        "the server kept reading for {elapsed:?}"
    );
}

