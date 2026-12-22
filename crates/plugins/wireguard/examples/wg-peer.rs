//! A loopback WireGuard peer for the embedded stack.
//!
//! It writes a client config and answers handshakes on 127.0.0.1. Decrypted
//! packets are discarded, so this checks the tunnel and the kill switch. It
//! does not forward traffic to the network.

use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::Duration;

fn key() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("random bytes");
    bytes
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut conf_path = None;
    while let Some(arg) = args.next() {
        if arg == "--conf" {
            conf_path = args.next();
        } else {
            eprintln!("usage: wg-peer --conf PATH");
            std::process::exit(2);
        }
    }
    let conf_path = conf_path.expect("usage: wg-peer --conf PATH");
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
    socket.set_nonblocking(true).expect("nonblocking");
    let port = socket.local_addr().expect("local addr").port();

    let client = StaticSecret::from(key());
    let server = StaticSecret::from(key());
    let client_public = PublicKey::from(&client);
    let server_public = PublicKey::from(&server);
    let text = format!(
        "[Interface]\nPrivateKey = {priv}\nAddress = 10.77.0.2/32\nDNS = 10.77.0.1\n\n[Peer]\nPublicKey = {pub}\nEndpoint = 127.0.0.1:{port}\nAllowedIPs = 0.0.0.0/0\nPersistentKeepalive = 25\n",
        priv = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, client.to_bytes()),
        pub = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, server_public.to_bytes()),
    );
    let mut file = std::fs::File::create(&conf_path).expect("create conf");
    file.write_all(text.as_bytes()).expect("write conf");
    file.sync_all().ok();
    drop(file);

    let mut tunn = Tunn::new(server, client_public, None, Some(25), 1, None);
    println!("listening 127.0.0.1:{port}");
    let _ = std::io::stdout().flush();

    let mut input = [0u8; 2048];
    let mut output = [0u8; 2048];
    let mut client_addr: Option<SocketAddr> = None;
    let mut announced = false;
    loop {
        match socket.recv_from(&mut input) {
            Ok((n, from)) => {
                client_addr = Some(from);
                let mut message = &input[..n];
                loop {
                    let result = tunn.decapsulate(Some(from.ip()), message, &mut output);
                    match result {
                        TunnResult::WriteToNetwork(bytes) => {
                            let _ = socket.send_to(bytes, from);
                        }
                        TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => {
                            break
                        }
                        TunnResult::Done | TunnResult::Err(_) => break,
                    }
                    message = &[];
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => {
                eprintln!("recv: {e}");
                thread::sleep(Duration::from_millis(50));
            }
        }
        if let Some(addr) = client_addr {
            if let TunnResult::WriteToNetwork(bytes) = tunn.update_timers(&mut output) {
                let _ = socket.send_to(bytes, addr);
            }
        }
        if !announced && tunn.time_since_last_handshake().is_some() {
            announced = true;
            println!("handshake");
            let _ = std::io::stdout().flush();
        }
        thread::sleep(Duration::from_millis(20));
    }
}
