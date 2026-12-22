#![cfg(feature = "wireguard")]

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

#[test]
fn saved_configuration_with_a_hostname_starts_an_embedded_handshake() {
    let root = std::env::temp_dir().join(format!("underpass-wg-hostname-{}", std::process::id()));
    let store = underpass_store::Store::open(&root.join("Underpass/session.db")).unwrap();
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(8)))
        .unwrap();
    let port = peer.local_addr().unwrap().port();
    let path = root.join("client.conf");
    let key = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
    std::fs::write(
        &path,
        format!(
            "[Interface]\nPrivateKey = {key}\nAddress = 10.0.0.2/32\nDNS = 10.0.0.1\n\n\
         [Peer]\nPublicKey = {key}\nEndpoint = localhost:{port}\nAllowedIPs = 0.0.0.0/0\n"
        ),
    )
    .unwrap();
    store
        .set_plugin_setting("wireguard", "host.enabled", b"on")
        .unwrap();
    store
        .set_plugin_setting(
            "wireguard",
            "configuration",
            path.to_str().unwrap().as_bytes(),
        )
        .unwrap();
    drop(store);
    let mut app = Command::new(env!("CARGO_BIN_EXE_underpass"))
        .env("LOCALAPPDATA", &root)
        .arg("--no-ui")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut packet = [0; 256];
    let received = peer.recv(&mut packet);
    app.stdin.take().unwrap().write_all(b"exit\n").unwrap();
    let status = app.wait().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(status.success());
    assert_eq!(received.unwrap(), 148);
    assert_eq!(&packet[..4], &[1, 0, 0, 0]);
}

#[test]
fn a_failed_tunnel_still_accepts_torrent_files() {
    let root = std::env::temp_dir().join(format!("underpass-wg-startup-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let torrent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bbb.torrent");
    std::fs::copy(torrent, root.join("sample.torrent")).unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_underpass"))
        .current_dir(&root)
        .env("LOCALAPPDATA", &root)
        .args(["--no-ui", "--log", "--wireguard-conf", "missing.conf"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    app.stdin
        .take()
        .unwrap()
        .write_all(b"add sample.torrent\nexit\n")
        .unwrap();
    let output = app.wait_with_output().unwrap();
    let store = underpass_store::Store::open(&root.join("Underpass/session.db")).unwrap();
    let torrents = store.list_torrents().unwrap();
    drop(store);
    std::fs::remove_dir_all(root).unwrap();

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("WireGuard could not start"));
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].name, "Big Buck Bunny");
}
