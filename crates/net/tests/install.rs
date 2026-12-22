//! Using the network before the host installs its stack must not fix the
//! system's stack in place of the one installed afterwards (a VPN).
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::Duration;
use underpass_net::NetStack;

struct Marked;
impl NetStack for Marked {
    fn tcp_connect(&self, _: SocketAddr, _: Duration) -> io::Result<TcpStream> {
        Err(io::Error::other("marked"))
    }
    fn tcp_socket(&self, _: SocketAddr) -> io::Result<tokio::net::TcpSocket> {
        Err(io::Error::other("marked"))
    }
    fn tcp_listen(&self, _: SocketAddr) -> io::Result<TcpListener> {
        Err(io::Error::other("marked"))
    }
    fn udp_bind(&self, _: SocketAddr, _: bool) -> io::Result<UdpSocket> {
        Err(io::Error::other("marked"))
    }
    fn resolve(&self, _: &str, _: u16) -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::other("marked"))
    }
    fn revision(&self) -> u64 {
        7
    }
}

#[test]
fn an_early_use_does_not_fix_the_system_stack() {
    assert!(!underpass_net::used_before_install());
    assert_eq!(underpass_net::stack().revision(), 0, "the system's, for now");
    assert!(underpass_net::used_before_install());
    underpass_net::install(Arc::new(Marked)).expect("the installed stack takes effect");
    assert_eq!(underpass_net::stack().revision(), 7);
    assert!(underpass_net::udp_bind(([127, 0, 0, 1], 0).into()).is_err());
    assert!(underpass_net::install(Arc::new(Marked)).is_err(), "installed once");
}
