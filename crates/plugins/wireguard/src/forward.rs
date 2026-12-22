use super::embedded::reserve;
use underpass_nat::pmp::{self, Protocol, Request, Response, ResultCode};
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::{tcp, udp},
    wire::IpEndpoint,
};
use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};

/// The gateway, request, reply and listening socket all live inside the tunnel.
pub(super) struct Forward {
    gateway: IpEndpoint,
    control: SocketHandle,
    _control_memory: underpass_budget::Reservation,
    listen: Option<(SocketHandle, underpass_budget::Reservation)>,
    requested: u16,
    mapped: Option<(u16, Instant)>,
    next: Instant,
}
impl Forward {
    pub fn new(
        gateway: Ipv4Addr,
        port: u16,
        sockets: &mut SocketSet<'static>,
    ) -> std::io::Result<Self> {
        let memory = reserve(4096)?;
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 1024]);
        let mut control = udp::Socket::new(buffer(), buffer());
        control
            .bind(49151)
            .map_err(|_| std::io::Error::other("tunnel mapping socket unavailable"))?;
        Ok(Self {
            gateway: IpEndpoint::new(gateway.into(), 5351),
            control: sockets.add(control),
            _control_memory: memory,
            listen: None,
            requested: port,
            mapped: None,
            next: Instant::now(),
        })
    }
    pub fn port(&self) -> Option<u16> {
        self.mapped
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(port, _)| port)
    }
    pub fn reset(&mut self, sockets: &mut SocketSet<'static>) {
        if let Some((handle, _)) = self.listen.take() {
            sockets.remove(handle);
        }
        self.mapped = None;
        self.next = Instant::now();
    }
    pub fn poll(&mut self, sockets: &mut SocketSet<'static>) {
        let now = Instant::now();
        if self.mapped.is_some() && self.port().is_none() {
            self.reset(sockets);
        }
        let control = sockets.get_mut::<udp::Socket>(self.control);
        if let Ok((packet, meta)) = control.recv() {
            if meta.endpoint == self.gateway && packet.get(1) == Some(&130) {
                if let Ok(Response::Map {
                    result: ResultCode::Success,
                    internal_port,
                    mapped_external_port,
                    lifetime,
                    ..
                }) = pmp::decode(packet)
                {
                    if internal_port == self.requested && mapped_external_port != 0 && lifetime != 0
                    {
                        self.mapped = Some((
                            mapped_external_port,
                            now + Duration::from_secs(lifetime.into()),
                        ));
                        self.next = now + Duration::from_secs(u64::from(lifetime / 2).max(1));
                    }
                }
            }
        }
        if now >= self.next {
            let packet = Request::Map {
                protocol: Protocol::Tcp,
                internal_port: self.requested,
                suggested_external_port: self.port().unwrap_or(0),
                lifetime: 120,
            }
            .encode();
            let _ = control.send_slice(&packet, self.gateway);
            self.next = now + Duration::from_secs(10);
        }
        if self.port().is_some() && self.listen.is_none() {
            const BUFFER: usize = 32 * 1024;
            if let Ok(memory) = reserve(BUFFER * 2 + 1024) {
                let buffer = || tcp::SocketBuffer::new(vec![0; BUFFER]);
                let mut listener = tcp::Socket::new(buffer(), buffer());
                if listener.listen(self.requested).is_ok() {
                    self.listen = Some((sockets.add(listener), memory));
                }
            }
        }
    }
    pub fn accept(
        &mut self,
        sockets: &SocketSet<'static>,
    ) -> Option<(SocketHandle, underpass_budget::Reservation, std::net::SocketAddr)> {
        let (handle, _) = self.listen.as_ref()?;
        let s = sockets.get::<tcp::Socket>(*handle);
        if s.state() != tcp::State::Established {
            return None;
        }
        let endpoint = s.remote_endpoint()?;
        let (handle, memory) = self.listen.take()?;
        Some((
            handle,
            memory,
            std::net::SocketAddr::new(endpoint.addr.into(), endpoint.port),
        ))
    }
}
