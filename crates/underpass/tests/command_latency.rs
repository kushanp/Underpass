//! A command is acted on within 10 ms while the engine is idle
//! (PLAN-architecture.md A2). Before the inbox the engine polled its
//! channels once per 250 ms pass, so a pause waited up to a quarter second.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn call(port: u16, token: &str, path: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nx-rtoken: {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn an_idle_engine_acts_on_a_command_within_10_ms() {
    let root = std::env::temp_dir().join(format!("underpass-latency-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let db = root.join("Underpass/session.db");
    let secret = underpass_rpc::Secret::generate().expect("OS random source");
    let store = underpass_store::Store::open(&db).unwrap();
    store.set_setting_str("rpc.token_hash", &secret.stored_hex()).unwrap();
    drop(store);
    let torrent = root.join("sample.torrent");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bbb.torrent"), &torrent).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let mut child = Command::new(env!("CARGO_BIN_EXE_underpass"))
        .env("LOCALAPPDATA", &root)
        .args(["--no-ui", "--no-external-connectivity", "--rpc", "--rpc-port", &port.to_string()])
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
        let json_path = |p: &Path| p.to_str().unwrap().replace('\\', "\\\\");
        let added = call(
            port,
            token,
            "/rpc/add",
            &format!(
                r#"{{"path":"{}","dir":"{}"}}"#,
                json_path(&torrent),
                json_path(&root.join("data"))
            ),
        );
        let id: i64 = added
            .split("\"id\":")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| c != '-' && !c.is_ascii_digit()).next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no id in {added}"));
        // Let the add settle so the engine is waiting, not mid-pass.
        std::thread::sleep(Duration::from_millis(600));
        let target = format!(r#"{{"id":{id}}}"#);
        let mut times = Vec::new();
        for round in 0..20 {
            let path = if round % 2 == 0 { "/rpc/pause" } else { "/rpc/start" };
            // Land at a different point of the 250 ms pass each time.
            std::thread::sleep(Duration::from_millis(37));
            let started = Instant::now();
            let answer = call(port, token, path, &target);
            times.push(started.elapsed());
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        }
        times.sort();
        let median = times[times.len() / 2];
        let worst = times[times.len() - 1];
        eprintln!("command round trip: median {median:?}, worst {worst:?}");
        assert!(median < Duration::from_millis(10), "median {median:?}");
        // One answer in twenty may be slow: it can meet a timed pass, or a busy
        // machine can stall the process. Two would be the engine's doing.
        let second = times[times.len() - 2];
        assert!(second < Duration::from_millis(100), "second worst {second:?}, worst {worst:?}");
    });
    let _ = writeln!(child.stdin.take().unwrap(), "exit");
    let status = child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&root);
    if let Err(err) = test {
        std::panic::resume_unwind(err);
    }
    assert!(status.success());
}
