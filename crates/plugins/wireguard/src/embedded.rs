use super::{
    config::Config,
    device::{DeviceQueue, MTU, QUEUE},
};
use boringtun::{
    noise::{Packet, Tunn, TunnResult},
    x25519::{PublicKey, StaticSecret},
};
use underpass_net::{
    virtual_io::{Datagram, Stream},
    NetStack, PacketSocket, TunnelTraffic,
};
use smoltcp::{
    iface::{Config as IfConfig, Interface, SocketHandle, SocketSet},
    socket::{tcp, udp},
    time::Instant as NetTime,
    wire::{HardwareAddress, IpCidr, IpEndpoint, Ipv4Cidr},
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

fn failure(msg: &'static str) -> io::Error {
    io::Error::other(msg)
}
pub(super) fn reserve(bytes: usize) -> io::Result<underpass_budget::Reservation> {
    underpass_budget::current()
        .try_reserve(underpass_budget::Pool::PeerBuffers, bytes)
        .ok_or_else(|| failure("tunnel buffer budget exhausted"))
}
fn dest(addr: SocketAddr) -> io::Result<IpEndpoint> {
    let IpAddr::V4(ip) = addr.ip() else {
        return Err(failure("IPv4 tunnel required"));
    };
    Ok(IpEndpoint::new(ip.into(), addr.port()))
}
fn would_block() -> io::Error {
    io::ErrorKind::WouldBlock.into()
}
struct Inner {
    wg: Tunn,
    transport: UdpSocket,
    endpoint: SocketAddr,
    iface: Interface,
    device: DeviceQueue,
    sockets: SocketSet<'static>,
    ip: Ipv4Addr,
    allowed: Vec<Ipv4Cidr>,
    port: u16,
    epoch: Instant,
    last_init: Option<Instant>,
    ready: bool,
    revision: u64,
    traffic: TunnelTraffic,
    forward: Option<super::forward::Forward>,
    _memory: underpass_budget::Reservation,
}
impl Inner {
    fn permitted(&self, addr: SocketAddr) -> bool {
        matches!(addr.ip(),IpAddr::V4(ip) if self.allowed.iter().any(|net| net.contains_addr(&ip)))
    }
    fn require(&self) -> io::Result<()> {
        if !self.ready {
            return Err(failure("Waiting for VPN"));
        }
        Ok(())
    }
    fn next_port(&mut self) -> u16 {
        self.port = if self.port == u16::MAX {
            49152
        } else {
            self.port + 1
        };
        self.port
    }

    fn send_wireguard(&mut self, bytes: &[u8]) {
        // The data header and authentication tag also make up an empty keepalive.
        const KEEPALIVE_SIZE: usize = 32;
        if self.transport.send(bytes).is_ok_and(|sent| sent == bytes.len())
            && bytes.len() > KEEPALIVE_SIZE
            && matches!(Tunn::parse_incoming_packet(bytes), Ok(Packet::PacketData(_)))
        {
            self.traffic.sent += bytes.len() as u64;
        }
    }
    fn pump(&mut self) {
        let now = Instant::now();
        let mut output = [0u8; 2048];
        let mut input = [0u8; 2048];
        for _ in 0..128 {
            let Ok(n) = self.transport.recv(&mut input) else {
                break;
            };
            let mut message = &input[..n];
            loop {
                let result = self
                    .wg
                    .decapsulate(Some(self.endpoint.ip()), message, &mut output);
                match result {
                    TunnResult::WriteToNetwork(bytes) => {
                        self.send_wireguard(bytes);
                    }
                    TunnResult::WriteToTunnelV4(bytes, src) => {
                        self.traffic.received += n as u64;
                        if bytes.len() <= MTU
                            && self.device.incoming.len() < QUEUE
                            && self.allowed.iter().any(|net| net.contains_addr(&src))
                        {
                            self.device.incoming.push_back(bytes.to_vec());
                        }
                        break;
                    }
                    TunnResult::WriteToTunnelV6(..) => {
                        self.traffic.received += n as u64;
                        break;
                    }
                    _ => break,
                }
                message = &[];
            }
        }
        if let TunnResult::WriteToNetwork(bytes) = self.wg.update_timers(&mut output) {
            self.send_wireguard(bytes);
        }
        let ready = self
            .wg
            .time_since_last_handshake()
            .is_some_and(|age| age < Duration::from_secs(180));
        if ready != self.ready {
            self.ready = ready;
            self.revision += 1;
            self.device = DeviceQueue::default();
            if let Some(f) = &mut self.forward {
                f.reset(&mut self.sockets);
            }
        }
        if !ready {
            if self
                .last_init
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
            {
                self.last_init = Some(now);
                if let TunnResult::WriteToNetwork(bytes) =
                    self.wg.format_handshake_initiation(&mut output, false)
                {
                    self.send_wireguard(bytes);
                }
            }
            return;
        }
        let timestamp = NetTime::from_millis(self.epoch.elapsed().as_millis() as i64);
        if let Some(f) = &mut self.forward {
            f.poll(&mut self.sockets);
        }
        self.iface
            .poll(timestamp, &mut self.device, &mut self.sockets);
        while let Some(packet) = self.device.outgoing.pop_front() {
            if let TunnResult::WriteToNetwork(bytes) = self.wg.encapsulate(&packet, &mut output) {
                self.send_wireguard(bytes);
            }
        }
    }
}
pub(crate) struct WgStack {
    inner: Arc<Mutex<Inner>>,
    dns: Ipv4Addr,
    config_filename: Option<String>,
}
impl WgStack {
    pub(crate) fn new(c: Config, config_filename: Option<String>) -> io::Result<Self> {
        let transport = UdpSocket::bind(if c.endpoint.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?;
        Self::with_transport(c, transport, config_filename)
    }
    fn with_transport(
        c: Config,
        transport: UdpSocket,
        config_filename: Option<String>,
    ) -> io::Result<Self> {
        let memory = reserve(2 * QUEUE * (MTU + 64))?;
        transport.connect(c.endpoint)?;
        transport.set_nonblocking(true)?;
        let mut device = DeviceQueue::default();
        let mut cfg = IfConfig::new(HardwareAddress::Ip);
        use std::hash::{BuildHasher, RandomState};
        cfg.random_seed = RandomState::new().hash_one(c.endpoint);
        let mut iface = Interface::new(cfg, &mut device, NetTime::from_millis(0));
        iface.update_ip_addrs(|ips| {
            let _ = ips.push(IpCidr::Ipv4(c.address));
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(c.address.address())
            .map_err(|_| failure("tunnel route unavailable"))?;
        let wg = Tunn::new(
            StaticSecret::from(c.key),
            PublicKey::from(c.peer),
            c.psk,
            c.keepalive,
            1,
            None,
        );
        let mut sockets = SocketSet::new(Vec::new());
        let forward = c
            .gateway
            .map(|ip| super::forward::Forward::new(ip, 6881, &mut sockets))
            .transpose()?;
        Ok(Self {
            dns: c.dns,
            config_filename,
            inner: Arc::new(Mutex::new(Inner {
                wg,
                transport,
                endpoint: c.endpoint,
                iface,
                device,
                sockets,
                forward,
                ip: c.address.address(),
                allowed: c.allowed,
                port: 49151,
                epoch: Instant::now(),
                last_init: None,
                ready: false,
                revision: 0,
                traffic: TunnelTraffic::default(),
                _memory: memory,
            })),
        })
    }
}
struct Handle {
    inner: Arc<Mutex<Inner>>,
    handle: SocketHandle,
    addr: SocketAddr,
    revision: u64,
    _memory: underpass_budget::Reservation,
}
impl Handle {
    fn active(&self) -> io::Result<std::sync::MutexGuard<'_, Inner>> {
        let inner = self.inner.lock().unwrap();
        inner.require()?;
        if inner.revision != self.revision {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(inner)
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.inner.lock().unwrap().sockets.remove(self.handle);
    }
}
impl Stream for Handle {
    fn peer(&self) -> SocketAddr {
        self.addr
    }
    fn close(&self) {
        self.inner
            .lock()
            .unwrap()
            .sockets
            .get_mut::<tcp::Socket>(self.handle)
            .abort();
    }
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.active()?;
        let s = inner.sockets.get_mut::<tcp::Socket>(self.handle);
        if s.can_recv() {
            return s
                .recv_slice(buf)
                .map_err(|_| failure("tunnel TCP read failed"));
        }
        if !s.is_active() || s.state() == tcp::State::CloseWait {
            return Ok(0);
        }
        Err(would_block())
    }
    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.active()?;
        let s = inner.sockets.get_mut::<tcp::Socket>(self.handle);
        if !s.is_active() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if !s.can_send() {
            return Err(would_block());
        }
        s.send_slice(buf)
            .map_err(|_| failure("tunnel TCP write failed"))
    }
}
impl Datagram for Handle {
    fn local_addr(&self) -> SocketAddr {
        self.addr
    }
    fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
        let mut inner = self.active()?;
        if !inner.permitted(addr) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        inner
            .sockets
            .get_mut::<udp::Socket>(self.handle)
            .send_slice(buf, dest(addr)?)
            .map_err(|_| would_block())?;
        Ok(buf.len())
    }
    fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut inner = self.active()?;
        let (data, meta) = inner
            .sockets
            .get_mut::<udp::Socket>(self.handle)
            .recv()
            .map_err(|_| would_block())?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok((
            n,
            SocketAddr::new(meta.endpoint.addr.into(), meta.endpoint.port),
        ))
    }
}
impl NetStack for WgStack {
    fn forwarded_port(&self) -> Option<u16> {
        self.inner.lock().unwrap().forward.as_ref()?.port()
    }
    fn accept_virtual(&self) -> Option<Box<dyn Stream>> {
        let mut inner = self.inner.lock().unwrap();
        let Inner {
            forward, sockets, ..
        } = &mut *inner;
        let (handle, memory, addr) = forward.as_mut()?.accept(sockets)?;
        Some(Box::new(Handle {
            handle,
            inner: self.inner.clone(),
            revision: inner.revision,
            addr,
            _memory: memory,
        }))
    }
    fn embedded(&self) -> bool {
        true
    }
    fn pump(&self) {
        self.inner.lock().unwrap().pump();
    }
    fn revision(&self) -> u64 {
        self.inner.lock().unwrap().revision
    }
    fn ready(&self) -> bool {
        self.inner.lock().unwrap().ready
    }
    fn tunnel(&self) -> Option<underpass_net::TunnelStatus> {
        let inner = self.inner.lock().unwrap();
        Some(underpass_net::TunnelStatus {
            connected: inner.ready,
            address: Some(inner.ip),
            kind: underpass_net::TunnelKind::Embedded {
                config_filename: self.config_filename.clone(),
                endpoint: inner.endpoint,
                handshake_age: inner.wg.time_since_last_handshake(),
            },
            traffic: Some(inner.traffic),
        })
    }
    fn virtual_tcp(&self, addr: SocketAddr) -> Option<io::Result<Box<dyn Stream>>> {
        Some((|| {
            let mut inner = self.inner.lock().unwrap();
            inner.require()?;
            if !inner.permitted(addr) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            const BUFFER: usize = 32 * 1024;
            let memory = reserve(BUFFER * 2 + 1024)?;
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; BUFFER]),
                tcp::SocketBuffer::new(vec![0; BUFFER]),
            );
            let local = inner.next_port();
            socket
                .connect(inner.iface.context(), dest(addr)?, local)
                .map_err(|_| failure("cannot open tunnel TCP socket"))?;
            let handle = inner.sockets.add(socket);
            Ok(Box::new(Handle {
                inner: self.inner.clone(),
                handle,
                addr,
                revision: inner.revision,
                _memory: memory,
            }) as Box<dyn Stream>)
        })())
    }
    fn packets(&self, addr: SocketAddr) -> io::Result<PacketSocket> {
        let mut inner = self.inner.lock().unwrap();
        inner.require()?;
        let port = if addr.port() == 0 {
            inner.next_port()
        } else {
            addr.port()
        };
        const BUFFER: usize = 8192;
        let memory = reserve(BUFFER * 2 + 2048)?;
        let buffer =
            || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 16], vec![0; BUFFER]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket
            .bind(port)
            .map_err(|_| failure("cannot bind tunnel UDP socket"))?;
        let handle = inner.sockets.add(socket);
        Ok(PacketSocket::virtual_socket(Arc::new(Handle {
            inner: self.inner.clone(),
            handle,
            addr: (inner.ip, port).into(),
            revision: inner.revision,
            _memory: memory,
        })))
    }
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return Ok(vec![(ip, port).into()]);
        }
        underpass_net::dns::resolve(
            self.packets((Ipv4Addr::UNSPECIFIED, 0).into())?,
            self.dns,
            name,
            port,
        )
    }
    fn tcp_connect(&self, _: SocketAddr, _: Duration) -> io::Result<TcpStream> {
        Err(failure("tunnel requires a virtual stream"))
    }
    fn tcp_socket(&self, _: SocketAddr) -> io::Result<tokio::net::TcpSocket> {
        Err(failure("tunnel requires a virtual stream"))
    }
    fn tcp_listen(&self, _: SocketAddr) -> io::Result<TcpListener> {
        Err(failure("tunnel does not have a forwarded port"))
    }
    fn udp_bind(&self, _: SocketAddr, _: bool) -> io::Result<UdpSocket> {
        Err(failure("tunnel requires a virtual datagram socket"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(secret: [u8; 32], peer: [u8; 32], octet: u8, endpoint: SocketAddr) -> Config {
        Config {
            key: secret,
            peer: PublicKey::from(&StaticSecret::from(peer)).to_bytes(),
            psk: None,
            address: Ipv4Cidr::new(Ipv4Addr::new(10, 1, 0, octet), 24),
            dns: Ipv4Addr::new(10, 1, 0, 2),
            endpoint,
            gateway: None,
            allowed: vec![Ipv4Cidr::new(Ipv4Addr::UNSPECIFIED, 0)],
            keepalive: Some(10),
        }
    }
    #[test]
    fn encrypted_loopback_carries_a_virtual_datagram() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let a_addr = a.local_addr().unwrap();
        let one = WgStack::with_transport(
            config([11; 32], [22; 32], 1, b.local_addr().unwrap()),
            a,
            Some("loopback.conf".into()),
        )
        .unwrap();
        let two = WgStack::with_transport(config([22; 32], [11; 32], 2, a_addr), b, None)
            .unwrap();
        assert!(matches!(
            one.tunnel().unwrap().kind,
            underpass_net::TunnelKind::Embedded { config_filename: Some(name), .. } if name == "loopback.conf"
        ));
        let until = Instant::now() + Duration::from_secs(5);
        assert!(one.packets((Ipv4Addr::UNSPECIFIED, 0).into()).is_err());
        while !one.ready() || !two.ready() {
            one.pump();
            two.pump();
            assert!(Instant::now() < until, "no handshake");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(one.tunnel().unwrap().traffic, Some(TunnelTraffic::default()));
        assert_eq!(two.tunnel().unwrap().traffic, Some(TunnelTraffic::default()));
        let tx = one.packets((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
        let rx = two.packets((Ipv4Addr::UNSPECIFIED, 8888).into()).unwrap();
        rx.set_nonblocking(true).unwrap();
        tx.send_to(b"tunnel test", rx.local_addr().unwrap())
            .unwrap();
        let mut buf = [0; 32];
        loop {
            one.pump();
            two.pump();
            if let Ok((n, from)) = rx.recv_from(&mut buf) {
                assert_eq!(&buf[..n], b"tunnel test");
                assert_eq!(from, tx.local_addr().unwrap());
                break;
            }
            assert!(Instant::now() < until, "no virtual UDP delivery");
        }
        let sender = one.tunnel().unwrap().traffic.unwrap();
        let receiver = two.tunnel().unwrap().traffic.unwrap();
        assert!(sender.sent > b"tunnel test".len() as u64);
        assert_eq!(sender.sent, receiver.received);
        assert_eq!(sender.received, 0);
        assert_eq!(receiver.sent, 0);
    }
}
