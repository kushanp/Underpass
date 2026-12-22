#![forbid(unsafe_code)]
mod config;
mod device;
mod embedded;
mod forward;
use underpass_net::NetStack;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adapter {
    pub index: u32,
    pub luid: u64,
    pub address: Ipv4Addr,
    pub dns: Option<Ipv4Addr>,
}
pub trait Platform: Send + Sync {
    fn adapter(&self, name: &str) -> Option<Adapter>;
    fn pin(&self, socket: &Socket, index: u32) -> io::Result<()>;
    fn traffic(&self, luid: u64) -> Option<underpass_net::TunnelTraffic>;
}

struct Bound {
    platform: Arc<dyn Platform>,
    name: String,
    route: RwLock<Option<Adapter>>,
    generation: AtomicU64,
}
impl Bound {
    fn refresh(&self) {
        let next = self.platform.adapter(&self.name);
        let mut guard = self.route.write().unwrap();
        if next != *guard {
            *guard = next;
            self.generation.fetch_add(1, Ordering::Release);
        }
    }
    fn route(&self) -> io::Result<Adapter> {
        self.route
            .read()
            .unwrap()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "Waiting for VPN"))
    }
    fn socket(&self, addr: SocketAddr, port: u16, ty: Type, proto: Protocol) -> io::Result<Socket> {
        if !addr.is_ipv4() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "IPv4 tunnel required",
            ));
        }
        let route = self.route()?;
        let s = Socket::new(Domain::IPV4, ty, Some(proto))?;
        self.platform.pin(&s, route.index)?;
        s.bind(&SocketAddr::from((route.address, port)).into())?;
        Ok(s)
    }
}
impl NetStack for Bound {
    fn tcp_connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        let s = self.socket(addr, 0, Type::STREAM, Protocol::TCP)?;
        s.connect_timeout(&addr.into(), timeout)?;
        Ok(s.into())
    }
    fn tcp_socket(&self, addr: SocketAddr) -> io::Result<tokio::net::TcpSocket> {
        let s = self.socket(addr, 0, Type::STREAM, Protocol::TCP)?;
        s.set_nonblocking(true)?;
        Ok(tokio::net::TcpSocket::from_std_stream(s.into()))
    }
    fn tcp_listen(&self, addr: SocketAddr) -> io::Result<TcpListener> {
        let s = self.socket(addr, addr.port(), Type::STREAM, Protocol::TCP)?;
        s.listen(128)?;
        Ok(s.into())
    }
    fn udp_bind(&self, addr: SocketAddr, _: bool) -> io::Result<UdpSocket> {
        self.socket(addr, addr.port(), Type::DGRAM, Protocol::UDP)
            .map(Into::into)
    }
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let route = self.route()?;
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return Ok(vec![(ip, port).into()]);
        }
        let server = route
            .dns
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "tunnel has no DNS server"))?;
        underpass_net::dns::resolve(self.packets((route.address, 0).into())?, server, name, port)
    }
    fn ready(&self) -> bool {
        self.route.read().unwrap().is_some()
    }
    fn tunnel(&self) -> Option<underpass_net::TunnelStatus> {
        let route = *self.route.read().unwrap();
        Some(underpass_net::TunnelStatus {
            connected: route.is_some(),
            address: route.map(|r| r.address),
            kind: underpass_net::TunnelKind::Adapter {
                name: self.name.clone(),
                index: route.map(|r| r.index),
            },
            traffic: route.and_then(|r| self.platform.traffic(r.luid)),
        })
    }
    fn revision(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

pub struct Builtin {
    platform: Arc<dyn Platform>,
    adapter: Option<String>,
    bound: Option<Arc<Bound>>,
    configuration: Option<String>,
    endpoint: Option<String>,
    gateway: Option<String>,
}
impl Builtin {
    pub fn new(
        platform: Arc<dyn Platform>,
        adapter: Option<String>,
        configuration: Option<String>,
        endpoint: Option<String>,
        gateway: Option<String>,
    ) -> Self {
        Self {
            platform,
            adapter,
            bound: None,
            configuration,
            endpoint,
            gateway,
        }
    }
}
/// Check that `path` names a WireGuard `.conf` file this plugin can run, so
/// a bad choice is reported when it is saved rather than on the next start.
/// A named endpoint is not resolved here; that happens at start-up.
pub fn check_configuration(path: &str) -> Result<(), String> {
    let file = std::path::Path::new(path);
    if !file.is_absolute()
        || !file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("conf"))
    {
        return Err("choose a WireGuard .conf file".into());
    }
    let text = std::fs::read_to_string(file).map_err(|_| "cannot read WireGuard configuration")?;
    config::parse(&text, |_, port| Ok(([127, 0, 0, 1], port).into())).map(|_| ())
}

fn text_setting(ctx: &mut underpass_plugin::HostCtx, key: &str) -> underpass_plugin::Result<Option<String>> {
    ctx.setting(key)?
        .map(String::from_utf8)
        .transpose()
        .map_err(|_| format!("invalid WireGuard {key}"))
        .map(|v| v.filter(|s| !s.trim().is_empty()))
}

impl Builtin {
    /// Bring the tunnel or the adapter binding up, and return the network
    /// stack the host is to install.
    fn start_transport(
        &mut self,
        ctx: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<Arc<dyn underpass_net::NetStack>> {
        if self.configuration.is_some() && self.adapter.is_some() {
            return Err("choose one WireGuard mode".into());
        }
        // The .conf file comes from --wireguard-conf, else from the settings
        // dialog. --wireguard-adapter overrides a saved file.
        let path = match (&self.configuration, &self.adapter) {
            (Some(path), _) => Some(path.clone()),
            (None, None) => text_setting(ctx, "configuration")?,
            (None, Some(_)) => None,
        };
        // A file cleared in the dialog turns the saved tunnel off too. Only a
        // database from before the setting existed falls back to the
        // configuration text saved by an earlier --wireguard-conf.
        let cleared = ctx.setting("configuration")?.is_some() && path.is_none();
        let saved_mode = ctx.setting("mode")?;
        if path.is_some()
            || (self.adapter.is_none() && !cleared && saved_mode.as_deref() == Some(b"embedded"))
        {
            // The configuration holds the private key: it is kept sealed to
            // this Windows user (an older version saved it in the clear).
            let saved_text = ctx
                .secret("conf")?
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| "invalid WireGuard conf")?
                .filter(|s| !s.trim().is_empty());
            let text = match &path {
                Some(path) => std::fs::read_to_string(path)
                    .map_err(|_| "cannot read WireGuard configuration")?,
                None => saved_text
                    .clone()
                    .ok_or("no saved WireGuard configuration")?,
            };
            // The endpoint and gateway saved on the last start belong to the
            // configuration they came from, so they are reused only while the
            // file is unchanged.
            let unchanged = saved_text.as_deref() == Some(text.as_str());
            let override_addr = self
                .endpoint
                .as_deref()
                .map(str::parse::<SocketAddr>)
                .transpose()
                .map_err(|_| "invalid WireGuard endpoint")?;
            let saved = if unchanged {
                text_setting(ctx, "endpoint")?.and_then(|s| s.parse().ok())
            } else {
                None
            };
            let mut config = config::parse(&text, |host, port| {
                if let Some(addr) = override_addr {
                    return Ok(addr);
                }
                // Only the outer VPN peer uses the system resolver. Torrent DNS
                // continues to use the DNS server inside the encrypted tunnel.
                use std::net::ToSocketAddrs;
                (host, port)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|addresses| addresses.min_by_key(SocketAddr::is_ipv6))
                    .or(saved)
                    .ok_or_else(|| format!("could not resolve WireGuard endpoint {host}:{port}"))
            })?;
            let gateway = match &self.gateway {
                Some(g) => Some(g.clone()),
                None if unchanged => text_setting(ctx, "gateway")?,
                None => None,
            };
            config.gateway = gateway
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|_| "invalid tunnel gateway")?;
            if let Some(gw) = config.gateway {
                if !config.allowed.iter().any(|n| n.contains_addr(&gw)) {
                    return Err("gateway outside AllowedIPs".into());
                }
            }

            let resolved = config.endpoint.to_string();
            let config_filename = path
                .as_deref()
                .and_then(|path| std::path::Path::new(path).file_name())
                .map(|name| name.to_string_lossy().into_owned());
            let stack = embedded::WgStack::new(config, config_filename).map_err(|e| e.to_string())?;
            ctx.set_setting("gateway", gateway.as_deref().unwrap_or("").as_bytes())?;
            ctx.set_secret("conf", text.as_bytes())?;
            ctx.set_setting("endpoint", resolved.as_bytes())?;
            ctx.set_setting("mode", b"embedded")?;
            if let Some(path) = &path {
                ctx.set_setting("configuration", path.as_bytes())?;
            }
            return Ok(Arc::new(stack));
        }
        let name = match &self.adapter {
            Some(name) => name.clone(),
            None => String::from_utf8(ctx.setting("adapter")?.unwrap_or_default())
                .map_err(|_| "invalid adapter name")?,
        };
        if name.trim().is_empty() {
            return Err(
                "choose a WireGuard .conf file in Plugin settings, or pass --wireguard-adapter NAME"
                    .into(),
            );
        }
        let bound = Arc::new(Bound {
            platform: self.platform.clone(),
            name: name.clone(),
            route: RwLock::new(None),
            generation: AtomicU64::new(0),
        });
        bound.refresh();
        ctx.set_setting("adapter", name.as_bytes())?;
        ctx.set_setting("mode", b"adapter")?;
        ctx.set_setting("configuration", b"")?;
        self.bound = Some(bound.clone());
        Ok(bound)
    }
}

impl underpass_plugin::Plugin for Builtin {
    fn settings(&self) -> &'static [underpass_plugin::Setting] {
        &[underpass_plugin::Setting {
            key: "configuration",
            label: "Configuration file (.conf)",
            kind: underpass_plugin::SettingKind::File {
                description: "WireGuard configuration",
                pattern: "*.conf",
            },
        }]
    }
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "wireguard",
            name: "WireGuard",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: false,
        }
    }
    fn init(
        &mut self,
        reg: &mut underpass_plugin::Registrar,
        ctx: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<()> {
        match self.start_transport(ctx) {
            Ok(stack) => reg.net_stack = Some(stack),
            Err(error) => {
                // Keep local commands and snapshots running while every torrent
                // socket is blocked. Only a successfully configured adapter is
                // polled by tick.
                let blocked = Bound {
                    platform: self.platform.clone(),
                    name: "configuration error".into(),
                    route: RwLock::new(None),
                    generation: AtomicU64::new(0),
                };
                reg.net_stack = Some(Arc::new(blocked));
                ctx.report_failure(format!("WireGuard could not start: {error}. Check the VPN settings and restart Underpass."));
            }
        }
        Ok(())
    }
    fn validate_setting(&self, key: &str, value: &str) -> underpass_plugin::Result<()> {
        match key {
            "configuration" => check_configuration(value),
            _ => Ok(()),
        }
    }
    /// LSD announces on the local network and UPnP opens a port on its
    /// router, both outside the tunnel.
    fn conflicts(&self) -> &'static [&'static str] {
        &["lsd", "natpmp-upnp"]
    }
    /// Traffic must not leave outside the tunnel because the plugin failed.
    fn fail_closed(&self) -> bool {
        true
    }
    fn tick(&mut self, _: &mut underpass_plugin::HostCtx) {
        if let Some(bound) = &self.bound {
            bound.refresh();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake(RwLock<Option<Adapter>>);
    impl Platform for Fake {
        fn adapter(&self, _: &str) -> Option<Adapter> {
            *self.0.read().unwrap()
        }
        fn pin(&self, _: &Socket, _: u32) -> io::Result<()> {
            Err(io::Error::other("test pin failure"))
        }
        fn traffic(&self, luid: u64) -> Option<underpass_net::TunnelTraffic> {
            assert_eq!(luid, 100);
            Some(underpass_net::TunnelTraffic {
                sent: 123,
                received: 456,
            })
        }
    }
    #[test]
    fn only_a_readable_valid_conf_file_is_accepted() {
        let dir = std::env::temp_dir().join(format!("underpass-wg-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let good = format!(
            "[Interface]\nPrivateKey = {key}\nAddress = 10.0.0.2/32\nDNS = 10.0.0.1\n\n\
             [Peer]\nPublicKey = {key}\nEndpoint = vpn.example.org:51820\nAllowedIPs = 0.0.0.0/0\n"
        );
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            path.display().to_string()
        };
        // A named endpoint is resolved at start-up, so it passes here.
        assert!(check_configuration(&write("ok.conf", &good)).is_ok());
        assert!(check_configuration(&write("ok.txt", &good)).is_err());
        assert!(check_configuration(&write("bad.conf", "[Interface]\n")).is_err());
        assert!(check_configuration(&dir.join("missing.conf").display().to_string()).is_err());
        assert!(check_configuration("relative.conf").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adapter_loss_and_recovery_change_generation_without_fallback() {
        let platform = Arc::new(Fake(RwLock::new(None)));
        let bound = Bound {
            platform: platform.clone(),
            name: "test".into(),
            route: RwLock::new(None),
            generation: AtomicU64::new(0),
        };
        let addr = (Ipv4Addr::LOCALHOST, 0).into();
        assert!(!bound.ready());
        assert!(bound.udp_bind(addr, false).is_err());
        assert!(bound.resolve("example.org", 80).is_err());
        let route = Adapter {
            address: Ipv4Addr::new(10, 1, 1, 1),
            index: 99,
            luid: 100,
            dns: None,
        };
        *platform.0.write().unwrap() = Some(route);
        bound.refresh();
        assert!(bound.ready());
        assert_eq!(bound.tunnel().unwrap().traffic, platform.traffic(route.luid));
        assert_eq!(bound.revision(), 1);
        assert!(bound.udp_bind(addr, false).is_err());
        *platform.0.write().unwrap() = None;
        bound.refresh();
        assert!(!bound.ready());
        assert_eq!(bound.tunnel().unwrap().traffic, None);
        assert_eq!(bound.revision(), 2);
        *platform.0.write().unwrap() = Some(route);
        bound.refresh();
        assert_eq!(bound.revision(), 3);
    }
}
