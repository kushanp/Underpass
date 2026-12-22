#![forbid(unsafe_code)]
use underpass_engine::{DhtConfig, DhtDriver};
use underpass_plugin::{InfoHash, PeerSource, Swarm};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

struct Source {
    driver: DhtDriver,
    port: u16,
    next: BTreeMap<InfoHash, Instant>,
    ticks: u32,
    bootstrap: std::sync::mpsc::Receiver<Vec<(InfoHash, underpass_core::PeerAddr)>>,
    /// Where a node id that moved to match our address (BEP 42) waits for
    /// the plugin's tick to save it.
    moved: MovedId,
}
type MovedId = std::sync::Arc<std::sync::Mutex<Option<[u8; 20]>>>;
fn create(port: u16, node_id: [u8; 20], moved: MovedId) -> Box<dyn PeerSource> {
    let driver = DhtDriver::new(DhtConfig {
        port,
        enabled: true,
        node_id: Some(node_id),
        ..Default::default()
    });
    let (tx, bootstrap) = std::sync::mpsc::channel();
    let _ = underpass_engine::net::spawn_blocking(move || {
        let seeds = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|rt| rt.block_on(underpass_dht::routing::resolve_public_bootstrap()))
            .unwrap_or_default();
        let _ = tx.send(seeds);
    });
    Box::new(Source {
        driver,
        port,
        next: BTreeMap::new(),
        ticks: 0,
        bootstrap,
        moved,
    })
}
impl PeerSource for Source {
    fn started(&mut self, hash: InfoHash) {
        self.next.remove(&hash);
    }
    fn stopped(&mut self, hash: InfoHash) {
        self.next.remove(&hash);
    }
    fn poll(&mut self, swarms: &[Swarm], found: &mut dyn FnMut(InfoHash, SocketAddr)) {
        if let Ok(seeds) = self.bootstrap.try_recv() {
            underpass_log::startup!("DHT: {} bootstrap node(s) resolved", seeds.len());
            self.driver.start(seeds);
        }
        let now = Instant::now();
        if self.driver.is_bootstrapped() {
            for s in swarms {
                if self.next.get(&s.hash).is_some_and(|t| now < *t)
                    || self.driver.is_looking_up(&s.hash)
                {
                    continue;
                }
                self.driver.announce(&s.hash, self.port);
                self.driver.find_peers(&s.hash);
                let seconds = if s.connected < 10 { 120 } else { 600 };
                self.next.insert(s.hash, now + Duration::from_secs(seconds));
            }
        }
        self.driver.pump();
        if let Some(id) = self.driver.take_id_change() {
            *self.moved.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
        }
        for (hash, addr) in self.driver.take_peers_by_hash() {
            found(hash, addr.to_socket());
        }
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks.is_multiple_of(120) {
            let stats = self.driver.stats();
            let c = self.driver.counters();
            underpass_log::info!("DHT: {} node(s) known, {} sent, {} answered, {} error(s), {} peer(s) found, {} malformed",
                stats.nodes_known,c.queries_sent,c.responses_received,c.errors_received,c.peers_discovered,stats.malformed_dropped);
        }
    }
    fn node_id(&self) -> Option<String> {
        Some(self.driver.node_id_hex())
    }
    fn shutdown(&mut self) {
        self.driver.shutdown();
    }
}

#[derive(Default)]
pub struct Builtin {
    moved: MovedId,
}
impl underpass_plugin::Plugin for Builtin {
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "dht",
            name: "Distributed hash table",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: true,
        }
    }
    fn init(
        &mut self,
        reg: &mut underpass_plugin::Registrar,
        ctx: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<()> {
        let node_id = node_id(ctx);
        let moved = self.moved.clone();
        reg.peer_source = Some(std::sync::Arc::new(move |port| create(port, node_id, moved.clone())));
        Ok(())
    }
    fn tick(&mut self, ctx: &mut underpass_plugin::HostCtx<'_>) {
        let moved = self.moved.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(id) = moved {
            if let Err(e) = ctx.set_setting(NODE_ID_KEY, &id) {
                underpass_log::warn!("DHT: the new node id could not be saved: {e}");
            }
        }
    }
}

/// The node id this install keeps (BEP 5): read from the plugin's settings,
/// or made at random the first time and saved. A node that cannot save it
/// still runs, with a new id next start.
fn node_id(ctx: &underpass_plugin::HostCtx) -> [u8; 20] {
    let (id, fresh) = kept_node_id(ctx.setting(NODE_ID_KEY).ok().flatten());
    if fresh {
        if let Err(e) = ctx.set_setting(NODE_ID_KEY, &id) {
            underpass_log::warn!("DHT: the node id could not be saved: {e}");
        }
    }
    id
}

/// The saved id if `saved` is one, else a new random one; true when new.
fn kept_node_id(saved: Option<Vec<u8>>) -> ([u8; 20], bool) {
    match saved.and_then(|v| <[u8; 20]>::try_from(v).ok()) {
        Some(id) => (id, false),
        None => (underpass_dht::routing::random_node_id(), true),
    }
}

/// Where the node id is kept in the plugin's settings.
const NODE_ID_KEY: &str = "node-id";

#[cfg(test)]
mod tests {
    use super::kept_node_id;

    #[test]
    fn the_node_id_is_made_once_and_kept() {
        let (first, fresh) = kept_node_id(None);
        assert!(fresh, "nothing saved: a new id, to be saved");
        assert_eq!(kept_node_id(Some(first.to_vec())), (first, false), "the saved id is reused");
        let (other, _) = kept_node_id(None);
        assert_ne!(first, other, "another install has its own");
        assert!(kept_node_id(Some(vec![1, 2, 3])).1, "a damaged value is replaced");
    }
}
