#![forbid(unsafe_code)]
//! Engine-thread API for compiled-in plugins.
use underpass_core::TorrentState;
use underpass_model::Command;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

pub type PluginError = String;
pub type Result<T> = std::result::Result<T, PluginError>;

#[derive(Clone, Copy, Debug)]
pub struct PluginInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub default_enabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Added(i64),
    StateChanged {
        id: i64,
        from: TorrentState,
        to: TorrentState,
    },
    Completed(i64),
    Error(i64),
    Removed(i64),
    Exiting,
}

pub struct TorrentView<'a> {
    pub id: i64,
    pub name: &'a str,
    pub state: TorrentState,
    pub directory: &'a str,
    pub files: &'a [String],
    pub completed_pieces: u32,
    pub piece_count: u32,
    pub download_rate: u64,
    pub upload_rate: u64,
}

pub enum Pool {
    Blocks,
    PeerBuffers,
}
pub trait Reservation {}
pub trait HostServices {
    fn torrent(&self, id: i64) -> Option<TorrentView<'_>>;
    fn visit_torrents(&self, visit: &mut dyn FnMut(TorrentView<'_>));
    fn submit(&mut self, command: Command) -> Result<()>;
    fn read(&self, plugin: &str, key: &str) -> Result<Option<Vec<u8>>>;
    fn write(&self, plugin: &str, key: &str, value: &[u8]) -> Result<()>;
    /// Seal `plain` so that only this Windows user can open it again.
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>>;
    /// Open what [`HostServices::protect`] sealed.
    fn unprotect(&self, sealed: &[u8]) -> Result<Vec<u8>>;
    fn spawn_blocking(&self, job: Box<dyn FnOnce() + Send>) -> Result<()>;
    fn reserve(&self, pool: Pool, bytes: usize) -> Option<Box<dyn Reservation>>;
    fn log(&self, plugin: &str, message: &'static str, torrent: Option<&str>, peer: Option<&str>);
    fn report_failure(&self, message: String);
    fn slow(&self, plugin: &str, operation: &str, elapsed: Duration);
}

/// What a sealed setting starts with, telling it from one saved in the clear.
const SEALED: &[u8] = b"sealed:dpapi:";

pub struct HostCtx<'a> {
    id: &'static str,
    host: &'a mut dyn HostServices,
}
impl HostCtx<'_> {
    pub fn torrent(&self, id: i64) -> Option<TorrentView<'_>> {
        self.host.torrent(id)
    }
    pub fn visit_torrents(&self, visit: &mut dyn FnMut(TorrentView<'_>)) {
        self.host.visit_torrents(visit)
    }
    pub fn submit(&mut self, command: Command) -> Result<()> {
        self.host.submit(command)
    }
    pub fn setting(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.host.read(self.id, key)
    }
    pub fn set_setting(&self, key: &str, value: &[u8]) -> Result<()> {
        self.host.write(self.id, key, value)
    }
    /// A setting kept sealed to this Windows user (a key, a password). A
    /// value saved in the clear by an older version is returned as it is;
    /// the next [`HostCtx::set_secret`] seals it.
    pub fn secret(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.host.read(self.id, key)? {
            Some(stored) => match stored.strip_prefix(SEALED) {
                Some(sealed) => self.host.unprotect(sealed).map(Some),
                None => Ok(Some(stored)),
            },
            None => Ok(None),
        }
    }
    /// Save a setting sealed to this Windows user; see [`HostCtx::secret`].
    pub fn set_secret(&self, key: &str, value: &[u8]) -> Result<()> {
        let mut stored = SEALED.to_vec();
        stored.extend_from_slice(&self.host.protect(value)?);
        self.host.write(self.id, key, &stored)
    }
    pub fn spawn_blocking(&self, job: impl FnOnce() + Send + 'static) -> Result<()> {
        self.host.spawn_blocking(Box::new(job))
    }
    pub fn reserve(&self, pool: Pool, bytes: usize) -> Option<Box<dyn Reservation>> {
        self.host.reserve(pool, bytes)
    }
    pub fn report_failure(&self, message: String) {
        self.host.report_failure(message);
    }
    pub fn log(&self, message: &'static str, torrent: Option<&str>, peer: Option<&str>) {
        self.host.log(self.id, message, torrent, peer)
    }
}

/// What the choker needs to know about one peer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub peer: u32,
    /// The peer wants data from us.
    pub interested: bool,
    /// We currently choke it.
    pub choked: bool,
    /// Its speed to us, bytes per second.
    pub down_rate: f64,
    /// Our speed to it, bytes per second.
    pub up_rate: f64,
}

pub trait ChokePolicy: Send {
    fn decide(&mut self, now: Instant, peers: &[Candidate], seeding: bool) -> Vec<(u32, bool)>;
}
/// Makes one choker per torrent. A plugin builds it in `init`, so it may
/// capture what it read then.
pub type ChokeFactory = std::sync::Arc<dyn Fn() -> Box<dyn ChokePolicy> + Send + Sync>;

pub trait PeerFilter: Send + Sync {
    fn accepts(&self, address: SocketAddr) -> bool;
}
pub trait PiecePolicy: Send + Sync {
    fn priority(&self, piece: u32) -> i64;
}
/// What a folder rule sees of a torrent that is about to be added.
pub struct NewTorrent<'a> {
    pub name: &'a str,
    /// Each file's path inside the torrent, `/` separated, and its size in bytes.
    pub files: &'a [(String, u64)],
}
/// Chooses the folder a new torrent is saved into when the user named none.
pub trait DirectoryPolicy: Send + Sync {
    /// An absolute folder, or `None` to leave the usual choice alone.
    fn directory(&self, torrent: &NewTorrent<'_>) -> Option<String>;
}
pub type InfoHash = [u8; 20];

pub struct Swarm {
    pub hash: InfoHash,
    pub connected: u32,
}
pub trait PeerSource {
    fn started(&mut self, hash: InfoHash);
    fn stopped(&mut self, hash: InfoHash);
    fn poll(&mut self, swarms: &[Swarm], found: &mut dyn FnMut(InfoHash, SocketAddr));
    fn node_id(&self) -> Option<String> {
        None
    }
    /// Whether this source finds peers on the local network (local service
    /// discovery), so the local addresses it names are dialled.
    fn local(&self) -> bool {
        false
    }
    fn shutdown(&mut self);
}
pub trait PortMapper {
    fn poll(&mut self);
    fn port(&self) -> Option<u16>;
    fn external_ip(&self) -> Option<std::net::Ipv4Addr>;
    fn shutdown(&mut self);
}
#[derive(Clone, Copy)]
pub enum AnnounceEvent {
    Started,
    Completed,
    None,
}
pub trait StopAnnounce: Send {
    fn send(&self) -> usize;
    fn count(&self) -> usize;
}

pub struct TrackerStatus {
    pub url: String,
    pub tier: usize,
    pub status: &'static str,
    pub next_announce_in: u64,
}
/// A tracker source is per torrent. The host moves it into the blocking pool for an announce.
pub trait TrackerSource: Send {
    fn due(&mut self, elapsed: u64) -> bool;
    fn set_port(&mut self, port: u16);
    fn set_progress(&mut self, up: u64, down: u64, left: u64, event: AnnounceEvent);
    fn announce(&mut self) -> Vec<String>;
    fn counters(&self) -> (u64, u64);
    fn tracker_statuses(&self) -> Vec<TrackerStatus> {
        Vec::new()
    }
    fn stop(&mut self, up: u64, down: u64, left: u64) -> Option<Box<dyn StopAnnounce>>;
    /// Replace the tracker list (URL, tier). A tracker that stays keeps its
    /// schedule. Returns the `stopped` announce owed to those that went.
    fn set_trackers(
        &mut self,
        trackers: Vec<(String, usize)>,
        up: u64,
        down: u64,
        left: u64,
    ) -> Option<Box<dyn StopAnnounce>>;
    /// A hybrid's v2 swarm hash, to announce under as well (BEP 52). A
    /// source that cannot is left in the torrent's own swarm.
    fn set_v2_hash(&mut self, _hash: Option<InfoHash>) {}
}
/// Makes a torrent's tracker source from its info hash, our peer id, the
/// listening port and its tracker list (URL, tier).
pub type TrackerFactory = std::sync::Arc<
    dyn Fn(InfoHash, [u8; 20], u16, Vec<(String, usize)>) -> Box<dyn TrackerSource> + Send + Sync,
>;
/// Makes the peer source from the listening port.
pub type SourceFactory = std::sync::Arc<dyn Fn(u16) -> Box<dyn PeerSource> + Send + Sync>;
/// Makes the port mapper from the listening port, the gateway and the local
/// address.
pub type MapperFactory =
    std::sync::Arc<dyn Fn(u16, SocketAddr, std::net::Ipv4Addr) -> Box<dyn PortMapper> + Send + Sync>;

#[derive(Clone, Copy)]
pub struct RpcCommand {
    pub name: &'static str,
    pub menu: Option<&'static str>,
}
/// What kind of value a setting holds, so the settings dialog can offer a
/// picker beside its text field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    Text,
    /// A file. The picker lists `description` files matching `pattern`,
    /// such as `"*.conf"`.
    File {
        description: &'static str,
        pattern: &'static str,
    },
    Folder,
}
#[derive(Clone, Copy)]
pub struct Setting {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: SettingKind,
}
#[derive(Default)]
pub struct Registrar {
    pub commands: &'static [RpcCommand],
    pub column: Option<&'static str>,
    pub tracker: Option<TrackerFactory>,
    pub peer_source: Option<SourceFactory>,
    pub port_mapper: Option<MapperFactory>,
    pub choke_policy: Option<ChokeFactory>,
    pub piece_policy: Option<std::sync::Arc<dyn PiecePolicy>>,
    /// Piece orders this plugin adds to Settings > Piece picking, beside the
    /// built-in ones. See `underpass_select::strategy` for how to write one.
    pub piece_strategies: Vec<std::sync::Arc<dyn underpass_select::StrategyFactory>>,
    pub peer_filters: Vec<std::sync::Arc<dyn PeerFilter>>,
    pub directory_policy: Option<std::sync::Arc<dyn DirectoryPolicy>>,
    /// The network every socket goes through, such as a VPN tunnel. The host
    /// installs it once, after every plugin's `init` and before any socket
    /// (`underpass_net::install`); without one it installs the system's.
    pub net_stack: Option<std::sync::Arc<dyn underpass_net::NetStack>>,
}

pub trait Plugin: Send {
    fn info(&self) -> PluginInfo;
    fn init(&mut self, reg: &mut Registrar, ctx: &mut HostCtx<'_>) -> Result<()>;
    fn settings(&self) -> &'static [Setting] {
        &[]
    }
    /// Check a value for one of [`Plugin::settings`] before it is saved. An
    /// empty value clears the setting and is not checked.
    fn validate_setting(&self, _key: &str, _value: &str) -> Result<()> {
        Ok(())
    }
    /// A saved setting changed. It applies at the next start unless the
    /// plugin acts on it here.
    fn setting_changed(&mut self, _key: &str, _ctx: &mut HostCtx<'_>) {}
    /// Plugins that must be off while this one is on.
    fn conflicts(&self) -> &'static [&'static str] {
        &[]
    }
    /// Whether a failed `init` must stop the client's start. A plugin that
    /// guards traffic (a VPN) fails closed; any other is turned off and the
    /// user is told why.
    fn fail_closed(&self) -> bool {
        false
    }
    fn command(&mut self, _: &str, _: Option<i64>, _: &mut HostCtx) -> Result<String> {
        Err("unknown command".into())
    }
    fn cell(&self, _: i64) -> String {
        String::new()
    }
    fn uses_piece_policy(&self, _: i64) -> bool {
        true
    }
    fn tick(&mut self, _ctx: &mut HostCtx<'_>) {}
    fn on_event(&mut self, _event: &Event, _ctx: &mut HostCtx<'_>) {}
    fn shutdown(&mut self, _ctx: &mut HostCtx<'_>, _deadline: Instant) {}
}

struct Entry {
    plugin: Box<dyn Plugin>,
    enabled: bool,
    active: Option<Registrar>,
    /// Why `init` failed, for a plugin that was on and could not start.
    failed: Option<String>,
}
#[derive(Default)]
pub struct Registry {
    entries: Vec<Entry>,
}
impl Registry {
    pub fn add(&mut self, plugin: impl Plugin + 'static) -> Result<()> {
        let info = plugin.info();
        if self.entries.iter().any(|e| e.plugin.info().id == info.id) {
            return Err(format!("duplicate plugin {}", info.id));
        }
        self.entries.push(Entry {
            plugin: Box::new(plugin),
            enabled: info.default_enabled,
            active: None,
            failed: None,
        });
        Ok(())
    }
    pub fn list(&self) -> impl Iterator<Item = (PluginInfo, bool)> + '_ {
        self.entries.iter().map(|e| (e.plugin.info(), e.enabled))
    }
    /// Why a plugin that was on could not start, if it could not.
    pub fn failure(&self, id: &str) -> Option<&str> {
        self.entries.iter().find(|e| e.plugin.info().id == id)?.failed.as_deref()
    }
    /// Plugins the enabled ones say must be off, with the one that says so.
    pub fn conflicts(&self) -> Vec<(&'static str, &'static str)> {
        self.entries
            .iter()
            .filter(|e| e.enabled)
            .flat_map(|e| e.plugin.conflicts().iter().map(move |off| (*off, e.plugin.info().id)))
            .collect()
    }
    /// Check a setting's value with the plugin that owns it.
    pub fn validate_setting(&self, id: &str, key: &str, value: &str) -> Result<()> {
        let e = self.entries.iter().find(|e| e.plugin.info().id == id).ok_or("unknown plugin")?;
        if !e.plugin.settings().iter().any(|s| s.key == key) {
            return Err("unknown plugin setting".into());
        }
        if value.is_empty() {
            return Ok(());
        }
        e.plugin.validate_setting(key, value)
    }
    /// Tell a running plugin one of its settings was saved.
    pub fn setting_changed(&mut self, id: &str, key: &str, host: &mut dyn HostServices) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.plugin.info().id == id && e.active.is_some()) {
            let id = e.plugin.info().id;
            e.plugin.setting_changed(key, &mut HostCtx { id, host });
        }
    }
    /// The network stack a running plugin registered, if any.
    pub fn net_stack(&self) -> Option<std::sync::Arc<dyn underpass_net::NetStack>> {
        self.extensions().find_map(|r| r.net_stack.clone())
    }
    pub fn extensions(&self) -> impl Iterator<Item = &Registrar> {
        self.entries.iter().filter_map(|e| e.active.as_ref())
    }
    pub fn settings(&self, id: &str) -> &'static [Setting] {
        self.entries
            .iter()
            .find(|e| e.plugin.info().id == id)
            .map_or(&[], |e| e.plugin.settings())
    }
    pub fn menus(&self) -> impl Iterator<Item = (&'static str, &'static str, &'static str)> + '_ {
        self.entries.iter().flat_map(|e| {
            e.active.iter().flat_map(move |r| {
                r.commands
                    .iter()
                    .filter_map(move |c| Some((e.plugin.info().id, c.name, c.menu?)))
            })
        })
    }
    pub fn column(&self) -> Option<(&'static str, &dyn Plugin)> {
        self.entries
            .iter()
            .find_map(|e| Some((e.active.as_ref()?.column?, e.plugin.as_ref())))
    }
    pub fn piece_policy(&self, id: i64) -> Option<std::sync::Arc<dyn PiecePolicy>> {
        self.entries
            .iter()
            .filter(|e| e.plugin.uses_piece_policy(id))
            .find_map(|e| e.active.as_ref()?.piece_policy.clone())
    }
    /// The piece orders every enabled plugin registered.
    pub fn piece_strategies(&self) -> Vec<std::sync::Arc<dyn underpass_select::StrategyFactory>> {
        self.extensions()
            .flat_map(|r| r.piece_strategies.iter().cloned())
            .collect()
    }
    pub fn directory_policy(&self) -> Option<std::sync::Arc<dyn DirectoryPolicy>> {
        self.extensions().find_map(|r| r.directory_policy.clone())
    }
    pub fn command(
        &mut self,
        id: &str,
        name: &str,
        torrent: Option<i64>,
        host: &mut dyn HostServices,
    ) -> Result<String> {
        let e = self
            .entries
            .iter_mut()
            .find(|e| e.plugin.info().id == id)
            .ok_or("unknown plugin")?;
        if !e
            .active
            .as_ref()
            .is_some_and(|r| r.commands.iter().any(|c| c.name == name))
        {
            return Err("unknown or disabled plugin command".into());
        }
        let id = e.plugin.info().id;
        e.plugin.command(name, torrent, &mut HostCtx { id, host })
    }
    pub fn switch(&mut self, id: &str, on: bool, host: &mut dyn HostServices) -> Result<()> {
        let e = self
            .entries
            .iter_mut()
            .find(|e| e.plugin.info().id == id)
            .ok_or("unknown plugin")?;
        let id = e.plugin.info().id;
        if on && e.active.is_none() {
            let mut r = Registrar::default();
            e.plugin.init(&mut r, &mut HostCtx { id, host })?;
            if r.net_stack.is_some() {
                // The stack is installed once, at start.
                return Err("this plugin applies at the next start".into());
            }
            e.active = Some(r);
            e.failed = None;
        } else if !on && e.active.is_some() {
            e.plugin.shutdown(
                &mut HostCtx { id, host },
                Instant::now() + Duration::from_secs(3),
            );
            e.active = None;
        }
        e.enabled = on;
        Ok(())
    }
    pub fn configure(&mut self, id: &str, enabled: bool) -> Result<()> {
        let e = self
            .entries
            .iter_mut()
            .find(|e| e.plugin.info().id == id)
            .ok_or_else(|| format!("unknown plugin {id}"))?;
        if e.active.is_some() {
            return Err(format!("plugin {id} already running"));
        }
        e.enabled = enabled;
        Ok(())
    }
    /// Start every enabled plugin. One that fails is turned off and the
    /// user told why, unless it fails closed: then the start stops.
    pub fn init(&mut self, host: &mut dyn HostServices) -> Result<()> {
        for entry in self
            .entries
            .iter_mut()
            .filter(|e| e.enabled && e.active.is_none())
        {
            let info = entry.plugin.info();
            let mut reg = Registrar::default();
            match entry.plugin.init(&mut reg, &mut HostCtx { id: info.id, host }) {
                Ok(()) => entry.active = Some(reg),
                Err(e) if entry.plugin.fail_closed() => return Err(format!("{}: {e}", info.id)),
                Err(e) => {
                    host.report_failure(format!(
                        "The {} plugin could not start, and is off until the next start: {e}",
                        info.name
                    ));
                    entry.failed = Some(e);
                }
            }
        }
        Ok(())
    }
    fn dispatch(
        &mut self,
        host: &mut dyn HostServices,
        op: &str,
        mut f: impl FnMut(&mut dyn Plugin, &mut HostCtx<'_>),
    ) {
        for entry in self.entries.iter_mut().filter(|e| e.active.is_some()) {
            let id = entry.plugin.info().id;
            let start = Instant::now();
            f(entry.plugin.as_mut(), &mut HostCtx { id, host });
            let elapsed = start.elapsed();
            if elapsed > Duration::from_millis(5) {
                host.slow(id, op, elapsed);
            }
        }
    }
    pub fn tick(&mut self, host: &mut dyn HostServices) {
        self.dispatch(host, "tick", |p, c| p.tick(c));
    }
    pub fn event(&mut self, event: &Event, host: &mut dyn HostServices) {
        self.dispatch(host, "event", |p, c| p.on_event(event, c));
    }
    pub fn shutdown(&mut self, host: &mut dyn HostServices, deadline: Instant) {
        self.dispatch(host, "shutdown", |p, c| p.shutdown(c, deadline));
        for entry in &mut self.entries {
            entry.active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Host {
        failures: RefCell<Vec<String>>,
        settings: RefCell<std::collections::BTreeMap<String, Vec<u8>>>,
    }
    impl HostServices for Host {
        fn torrent(&self, _: i64) -> Option<TorrentView<'_>> {
            None
        }
        fn visit_torrents(&self, _: &mut dyn FnMut(TorrentView<'_>)) {}
        fn submit(&mut self, _: Command) -> Result<()> {
            Ok(())
        }
        fn read(&self, _: &str, key: &str) -> Result<Option<Vec<u8>>> {
            Ok(self.settings.borrow().get(key).cloned())
        }
        fn write(&self, _: &str, key: &str, value: &[u8]) -> Result<()> {
            self.settings.borrow_mut().insert(key.into(), value.to_vec());
            Ok(())
        }
        fn protect(&self, plain: &[u8]) -> Result<Vec<u8>> {
            Ok(plain.iter().map(|b| b ^ 0x5A).collect())
        }
        fn unprotect(&self, sealed: &[u8]) -> Result<Vec<u8>> {
            Ok(sealed.iter().map(|b| b ^ 0x5A).collect())
        }
        fn spawn_blocking(&self, _: Box<dyn FnOnce() + Send>) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, _: Pool, _: usize) -> Option<Box<dyn Reservation>> {
            None
        }
        fn log(&self, _: &str, _: &'static str, _: Option<&str>, _: Option<&str>) {}
        fn report_failure(&self, message: String) {
            self.failures.borrow_mut().push(message);
        }
        fn slow(&self, _: &str, _: &str, _: Duration) {}
    }

    struct Fake {
        id: &'static str,
        fails: bool,
        closed: bool,
        conflicts: &'static [&'static str],
        changed: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    fn fake(id: &'static str) -> Fake {
        Fake { id, fails: false, closed: false, conflicts: &[], changed: Default::default() }
    }
    impl Plugin for Fake {
        fn info(&self) -> PluginInfo {
            PluginInfo { id: self.id, name: self.id, version: "1", default_enabled: true }
        }
        fn init(&mut self, _: &mut Registrar, _: &mut HostCtx<'_>) -> Result<()> {
            if self.fails {
                Err("no program".into())
            } else {
                Ok(())
            }
        }
        fn settings(&self) -> &'static [Setting] {
            &[Setting { key: "folder", label: "Folder", kind: SettingKind::Folder }]
        }
        fn validate_setting(&self, _: &str, value: &str) -> Result<()> {
            if value.starts_with('/') {
                Ok(())
            } else {
                Err("not absolute".into())
            }
        }
        fn setting_changed(&mut self, key: &str, _: &mut HostCtx<'_>) {
            self.changed.lock().unwrap().push(key.into());
        }
        fn conflicts(&self) -> &'static [&'static str] {
            self.conflicts
        }
        fn fail_closed(&self) -> bool {
            self.closed
        }
    }

    #[test]
    fn a_failed_plugin_is_turned_off_and_named() {
        let mut registry = Registry::default();
        registry.add(Fake { fails: true, ..fake("broken") }).unwrap();
        registry.add(fake("fine")).unwrap();
        let mut host = Host::default();
        registry.init(&mut host).unwrap();
        assert_eq!(registry.extensions().count(), 1);
        assert_eq!(registry.failure("broken"), Some("no program"));
        assert_eq!(registry.failure("fine"), None);
        let failures = host.failures.borrow();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("broken") && failures[0].contains("no program"));
    }

    #[test]
    fn a_secret_is_stored_sealed_and_read_back_open() {
        let mut host = Host::default();
        let ctx = HostCtx { id: "vpn", host: &mut host };
        ctx.set_secret("conf", b"PrivateKey = abc").unwrap();
        assert_eq!(ctx.secret("conf").unwrap().as_deref(), Some(&b"PrivateKey = abc"[..]));
        let stored = ctx.setting("conf").unwrap().unwrap();
        assert!(stored.starts_with(SEALED), "kept sealed");
        assert!(!stored.windows(10).any(|w| w == b"PrivateKey"), "no clear text in the store");
        // A value an older version saved in the clear still reads.
        ctx.set_setting("old", b"PrivateKey = def").unwrap();
        assert_eq!(ctx.secret("old").unwrap().as_deref(), Some(&b"PrivateKey = def"[..]));
        assert_eq!(ctx.secret("none").unwrap(), None);
    }

    #[test]
    fn a_fail_closed_plugin_stops_the_start() {
        let mut registry = Registry::default();
        registry.add(Fake { fails: true, closed: true, ..fake("vpn") }).unwrap();
        let error = registry.init(&mut Host::default()).unwrap_err();
        assert_eq!(error, "vpn: no program");
    }

    #[test]
    fn conflicts_come_from_enabled_plugins_only() {
        let mut registry = Registry::default();
        registry.add(Fake { conflicts: &["lsd"], ..fake("vpn") }).unwrap();
        registry.add(fake("lsd")).unwrap();
        assert_eq!(registry.conflicts(), vec![("lsd", "vpn")]);
        registry.configure("vpn", false).unwrap();
        assert!(registry.conflicts().is_empty());
    }

    #[test]
    fn settings_are_checked_by_their_plugin() {
        let mut registry = Registry::default();
        let changed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        registry.add(Fake { changed: changed.clone(), ..fake("rules") }).unwrap();
        assert_eq!(registry.validate_setting("rules", "folder", "relative"), Err("not absolute".into()));
        assert_eq!(registry.validate_setting("rules", "folder", "/data"), Ok(()));
        assert_eq!(registry.validate_setting("rules", "folder", ""), Ok(()), "empty clears");
        assert!(registry.validate_setting("rules", "other", "/x").is_err());
        assert!(registry.validate_setting("nobody", "folder", "/x").is_err());
        let mut host = Host::default();
        registry.setting_changed("rules", "folder", &mut host);
        assert!(changed.lock().unwrap().is_empty(), "not running yet");
        registry.init(&mut host).unwrap();
        registry.setting_changed("rules", "folder", &mut host);
        assert_eq!(*changed.lock().unwrap(), vec!["folder".to_string()]);
    }
}
