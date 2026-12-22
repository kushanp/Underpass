#![forbid(unsafe_code)]
use underpass_engine::{NatConfig, NatDriver};
use underpass_plugin::PortMapper;
use std::net::{Ipv4Addr, SocketAddr};
struct Mapper(NatDriver);
fn create(port: u16, gateway: SocketAddr, internal_ip: Ipv4Addr) -> Box<dyn PortMapper> {
    let mut driver = NatDriver::new(NatConfig {
        internal_port: port,
        enabled: true,
        gateway,
        internal_ip,
        ..Default::default()
    });
    driver.start();
    Box::new(Mapper(driver))
}
impl PortMapper for Mapper {
    fn poll(&mut self) {
        self.0.pump();
    }
    fn port(&self) -> Option<u16> {
        self.0.mapping().map(|m| m.external_port)
    }
    fn external_ip(&self) -> Option<Ipv4Addr> {
        self.0.external_ip()
    }
    fn shutdown(&mut self) {
        self.0.shutdown();
    }
}

pub struct Builtin;
impl underpass_plugin::Plugin for Builtin {
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "natpmp-upnp",
            name: "NAT-PMP and UPnP",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: true,
        }
    }
    fn init(
        &mut self,
        reg: &mut underpass_plugin::Registrar,
        _: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<()> {
        reg.port_mapper = Some(std::sync::Arc::new(create));
        Ok(())
    }
}
