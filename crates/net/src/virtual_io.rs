use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

pub trait Stream: Send + Sync {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&self, buf: &[u8]) -> io::Result<usize>;
    fn peer(&self) -> SocketAddr;
    fn close(&self);
}
pub trait Datagram: Send + Sync {
    fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize>;
    fn recv_from(&self, data: &mut [u8]) -> io::Result<(usize, SocketAddr)>;
    fn local_addr(&self) -> SocketAddr;
}
fn wait<T>(timeout: Option<Duration>, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        let result = op();
        if !matches!(&result,Err(e) if e.kind()==io::ErrorKind::WouldBlock) {
            return result;
        }
        if timeout == Some(Duration::ZERO) {
            return result;
        }
        if timeout.is_some_and(|t| start.elapsed() >= t) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub enum Connection {
    Native(TcpStream),
    Virtual {
        stream: Box<dyn Stream>,
        read: Option<Duration>,
        write: Option<Duration>,
        nonblocking: bool,
    },
}
impl From<TcpStream> for Connection {
    fn from(value: TcpStream) -> Self {
        Self::Native(value)
    }
}
impl Connection {
    pub fn virtual_stream(stream: Box<dyn Stream>, timeout: Duration) -> Self {
        Self::Virtual {
            stream,
            read: Some(timeout),
            write: Some(timeout),
            nonblocking: false,
        }
    }
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Native(s) => s.peer_addr(),
            Self::Virtual { stream, .. } => Ok(stream.peer()),
        }
    }
    /// Give up the socket: the native stream, or the tunnel stream as `Err`.
    pub fn into_inner(self) -> Result<TcpStream, Box<dyn Stream>> {
        match self {
            Self::Native(s) => Ok(s),
            Self::Virtual { stream, .. } => Err(stream),
        }
    }
    pub fn set_nodelay(&self, value: bool) -> io::Result<()> {
        match self {
            Self::Native(s) => s.set_nodelay(value),
            _ => Ok(()),
        }
    }
    pub fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Native(s) => s.set_read_timeout(t),
            Self::Virtual { read, .. } => {
                *read = t;
                Ok(())
            }
        }
    }
    pub fn set_write_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Native(s) => s.set_write_timeout(t),
            Self::Virtual { write, .. } => {
                *write = t;
                Ok(())
            }
        }
    }
    pub fn set_nonblocking(&mut self, v: bool) -> io::Result<()> {
        match self {
            Self::Native(s) => s.set_nonblocking(v),
            Self::Virtual { nonblocking, .. } => {
                *nonblocking = v;
                Ok(())
            }
        }
    }
    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        match self {
            Self::Native(s) => s.shutdown(how),
            Self::Virtual { stream, .. } => {
                stream.close();
                Ok(())
            }
        }
    }
}
impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Native(s) => s.read(buf),
            Self::Virtual {
                stream,
                read,
                nonblocking,
                ..
            } => wait(
                if *nonblocking {
                    Some(Duration::ZERO)
                } else {
                    *read
                },
                || stream.read(buf),
            ),
        }
    }
}
impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Native(s) => s.write(buf),
            Self::Virtual {
                stream,
                write,
                nonblocking,
                ..
            } => wait(
                if *nonblocking {
                    Some(Duration::ZERO)
                } else {
                    *write
                },
                || stream.write(buf),
            ),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub enum PacketSocket {
    Native(UdpSocket),
    Virtual {
        socket: Arc<dyn Datagram>,
        peer: Option<SocketAddr>,
        timeout: std::cell::Cell<Option<Duration>>,
    },
}
impl From<UdpSocket> for PacketSocket {
    fn from(socket: UdpSocket) -> Self {
        Self::Native(socket)
    }
}
impl PacketSocket {
    pub fn virtual_socket(socket: Arc<dyn Datagram>) -> Self {
        Self::Virtual {
            socket,
            peer: None,
            timeout: Default::default(),
        }
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Native(s) => s.try_clone().map(Self::Native),
            Self::Virtual {
                socket,
                peer,
                timeout,
            } => Ok(Self::Virtual {
                socket: socket.clone(),
                peer: *peer,
                timeout: timeout.clone(),
            }),
        }
    }
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Native(s) => s.local_addr(),
            Self::Virtual { socket, .. } => Ok(socket.local_addr()),
        }
    }
    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Native(s) => s.set_read_timeout(t),
            Self::Virtual { timeout, .. } => {
                timeout.set(t);
                Ok(())
            }
        }
    }
    pub fn set_nonblocking(&self, v: bool) -> io::Result<()> {
        match self {
            Self::Native(s) => s.set_nonblocking(v),
            Self::Virtual { timeout, .. } => {
                timeout.set(v.then_some(Duration::ZERO));
                Ok(())
            }
        }
    }
    pub fn connect(&mut self, addr: SocketAddr) -> io::Result<()> {
        match self {
            Self::Native(s) => s.connect(addr),
            Self::Virtual { peer, .. } => {
                *peer = Some(addr);
                Ok(())
            }
        }
    }
    pub fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
        match self {
            Self::Native(s) => s.send_to(data, addr),
            Self::Virtual { socket, .. } => socket.send_to(data, addr),
        }
    }
    pub fn send(&self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Native(s) => s.send(data),
            Self::Virtual { socket, peer, .. } => {
                socket.send_to(data, peer.ok_or(io::ErrorKind::NotConnected)?)
            }
        }
    }
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        match self {
            Self::Native(s) => s.recv_from(buf),
            Self::Virtual {
                socket,
                peer,
                timeout,
            } => wait(timeout.get(), || {
                let (n, from) = socket.recv_from(buf)?;
                if peer.is_some_and(|p| p != from) {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    Ok((n, from))
                }
            }),
        }
    }
    pub fn recv(&self, data: &mut [u8]) -> io::Result<usize> {
        self.recv_from(data).map(|(n, _)| n)
    }
}
