#![cfg(feature = "folder-rules")]
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn call(port: u16, token: &str, method: &str, path: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    write!(stream,"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nx-rtoken: {token}\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}
/// The plugin list and plugin commands need the token. The retired
/// sequential plugin's `--enable-plugin` is accepted, so an old shortcut
/// still starts the client.
#[test]
fn plugin_list_and_per_torrent_command_use_authenticated_rpc() {
    let root = std::env::temp_dir().join(format!("underpass-plugin-rpc-{}", std::process::id()));
    let db = root.join("Underpass/session.db");
    let secret = underpass_rpc::Secret::generate().expect("OS random source");
    let store = underpass_store::Store::open(&db).unwrap();
    store
        .set_setting_str("rpc.token_hash", &secret.stored_hex())
        .unwrap();
    drop(store);
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let mut child = Command::new(env!("CARGO_BIN_EXE_underpass"))
        .env("LOCALAPPDATA", &root)
        .args([
            "--no-ui",
            "--no-external-connectivity",
            "--rpc",
            "--rpc-port",
            &port.to_string(),
            "--enable-plugin",
            "sequential",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let test = std::panic::catch_unwind(|| {
        let until = Instant::now() + Duration::from_secs(8);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < until, "RPC startup timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
        let token = secret.plaintext();
        assert!(call(port, "incorrect", "GET", "/rpc/plugins", "").starts_with("HTTP/1.1 401"));
        let listing = call(port, token, "GET", "/rpc/plugins", "");
        assert!(listing.contains("\"id\":\"folder-rules\""));
        assert!(!listing.contains("\"id\":\"sequential\""), "retired");
        let body =
            r#"{"magnet":"magnet:?xt=urn:btih:0123456789012345678901234567890123456789&dn=test"}"#;
        assert!(call(port, token, "POST", "/rpc/add", body).contains("\"id\":-1"));
        let target = r#"{"id":-1}"#;
        assert!(call(port, "incorrect", "POST", "/rpc/plugin/folder-rules/status", target)
            .starts_with("HTTP/1.1 401"));
        // With the token, a command the plugin does not offer is refused.
        let unknown = call(port, token, "POST", "/rpc/plugin/folder-rules/status", target);
        assert!(unknown.starts_with("HTTP/1.1 400"), "{unknown}");
        assert!(call(port, token, "POST", "/rpc/plugin/sequential/toggle", target)
            .starts_with("HTTP/1.1 400"));
    });
    let _ = writeln!(child.stdin.take().unwrap(), "exit");
    let status = child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
    if let Err(err) = test {
        std::panic::resume_unwind(err);
    }
    assert!(status.success());
}
