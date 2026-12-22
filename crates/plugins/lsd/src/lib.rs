#![forbid(unsafe_code)]
use underpass_engine::{LsdConfig, LsdDriver};
use underpass_plugin::{InfoHash, PeerSource, Swarm};
struct Source(LsdDriver);
fn create(port: u16) -> Box<dyn PeerSource> {
    let mut driver = LsdDriver::new(LsdConfig {
        port,
        enabled: true,
        local_addr: None,
    });
    driver.start();
    Box::new(Source(driver))
}
impl PeerSource for Source {
    fn started(&mut self, hash: InfoHash) {
        self.0.add_infohash(hash);
    }
    fn stopped(&mut self, hash: InfoHash) {
        self.0.remove_infohash(&hash);
    }
    fn poll(&mut self, _: &[Swarm], found: &mut dyn FnMut(InfoHash, std::net::SocketAddr)) {
        self.0.pump();
        for (hash, addr) in self.0.take_peers() {
            found(hash, addr.to_socket());
        }
    }
    fn local(&self) -> bool {
        true
    }
    fn shutdown(&mut self) {
        self.0.shutdown();
    }
}

pub struct Builtin;
impl underpass_plugin::Plugin for Builtin {
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "lsd",
            name: "Local service discovery",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: true,
        }
    }
    fn init(
        &mut self,
        reg: &mut underpass_plugin::Registrar,
        _: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<()> {
        reg.peer_source = Some(std::sync::Arc::new(create));
        Ok(())
    }
}
