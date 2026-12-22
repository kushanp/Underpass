#![forbid(unsafe_code)]
//! Process-wide torrent transport, shared by the engine and its network pool.
pub mod dns;
pub mod virtual_io;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
pub use virtual_io::{Connection, PacketSocket};

/// A VPN stack's state, for the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelStatus {
    /// The tunnel is ready to carry traffic. When false the kill switch holds every transfer.
    pub connected: bool,
    /// This side's address inside the tunnel, once known.
    pub address: Option<std::net::Ipv4Addr>,
    pub kind: TunnelKind,
    pub traffic: Option<TunnelTraffic>,
}

/// Cumulative data bytes observed by the tunnel or its operating system interface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TunnelTraffic {
    pub sent: u64,
    pub received: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelKind {
    Embedded {
        config_filename: Option<String>,
        endpoint: SocketAddr,
        handshake_age: Option<Duration>,
    },
    Adapter {
        name: String,
        index: Option<u32>,
    },
}

pub trait NetStack: Send + Sync {
    /// `None` for the plain OS stack, which has no tunnel to report.
    fn tunnel(&self) -> Option<TunnelStatus> {
        None
    }
    fn forwarded_port(&self) -> Option<u16> {
        None
    }
    fn accept_virtual(&self) -> Option<Box<dyn virtual_io::Stream>> {
        None
    }
    fn virtual_tcp(&self, _addr: SocketAddr) -> Option<io::Result<Box<dyn virtual_io::Stream>>> {
        None
    }
    fn packets(&self, addr: SocketAddr) -> io::Result<PacketSocket> {
        self.udp_bind(addr, false).map(Into::into)
    }
    fn pump(&self) {}
    fn embedded(&self) -> bool {
        false
    }
    fn connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<Connection> {
        match self.virtual_tcp(addr) {
            Some(v) => v.map(|socket| Connection::virtual_stream(socket, timeout)),
            None => self.tcp_connect(addr, timeout).map(Into::into),
        }
    }

    fn tcp_connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream>;
    fn tcp_socket(&self, destination: SocketAddr) -> io::Result<tokio::net::TcpSocket>;
    fn tcp_listen(&self, local: SocketAddr) -> io::Result<TcpListener>;
    fn udp_bind(&self, local: SocketAddr, reuse: bool) -> io::Result<UdpSocket>;
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
    fn revision(&self) -> u64 {
        0
    }
    fn ready(&self) -> bool {
        true
    }
}

pub struct OsStack;
impl NetStack for OsStack {
    fn tcp_connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        TcpStream::connect_timeout(&addr, timeout)
    }
    fn tcp_socket(&self, addr: SocketAddr) -> io::Result<tokio::net::TcpSocket> {
        if addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()
        } else {
            tokio::net::TcpSocket::new_v6()
        }
    }
    fn tcp_listen(&self, local: SocketAddr) -> io::Result<TcpListener> {
        TcpListener::bind(local)
    }
    fn udp_bind(&self, local: SocketAddr, reuse: bool) -> io::Result<UdpSocket> {
        if !reuse {
            return UdpSocket::bind(local);
        }
        let socket = Socket::new(Domain::for_address(local), Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.bind(&local.into())?;
        Ok(socket.into())
    }
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        (name, port).to_socket_addrs().map(Iterator::collect)
    }
}
static NETWORK: OnceLock<Arc<dyn NetStack>> = OnceLock::new();
/// Set when something used the network before the host installed the stack.
static USED_EARLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SYSTEM: OsStack = OsStack;

/// Install the network every socket goes through. The host does this once,
/// after the plugins have started and before any torrent socket; a second
/// call is refused.
pub fn install(stack: Arc<dyn NetStack>) -> io::Result<()> {
    NETWORK
        .set(stack)
        .map_err(|_| io::Error::other("network stack already initialized"))
}

/// The installed network. Before [`install`] it is the system's, but only for
/// that call: it is not fixed, so a VPN installed afterwards still takes
/// effect, and [`used_before_install`] reports the early use for the log.
pub fn stack() -> &'static dyn NetStack {
    match NETWORK.get() {
        Some(stack) => stack.as_ref(),
        None => {
            USED_EARLY.store(true, std::sync::atomic::Ordering::Relaxed);
            &SYSTEM
        }
    }
}

/// Whether the network was used before a stack was installed: a socket that
/// may have gone around a VPN.
pub fn used_before_install() -> bool {
    USED_EARLY.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn udp_bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    stack().udp_bind(addr, false)
}
pub fn async_udp_bind(addr: SocketAddr) -> io::Result<tokio::net::UdpSocket> {
    let socket = udp_bind(addr)?;
    socket.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(socket)
}
