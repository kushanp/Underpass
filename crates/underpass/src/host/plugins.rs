use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use underpass_core::TorrentState;
use underpass_log::Level;
use underpass_model::Command;
use underpass_store::Store;
use super::{arg_value, client_id, data_dir, log_torrent, report_failure};
use super::run_loop::Publisher;
use super::torrent::TorrentHandle;
use underpass_plugin::{Event, HostServices, Registry, TorrentView};
use std::collections::VecDeque;

/// Plugins switched on or off at once; every other plugin picks up its
/// enabled flag on the next start. None does now: the one that did, the
/// sequential plugin, was retired for the built-in piece orders.
const LIVE_SWITCHES: &[&str] = &[];

/// Plugins that no longer exist, which `--enable-plugin` and
/// `--disable-plugin` accept with a warning rather than refusing to start.
const RETIRED: &[(&str, &str)] = &[(
    "sequential",
    "the sequential plugin was retired: choose Sequential under Settings > Piece picking, or per torrent under Piece picking in its menu",
)];

pub(super) fn configured(argv: &[String]) -> underpass_plugin::Result<Registry> {
    let mut registry = Registry::default();
    #[cfg(feature = "tit-for-tat")]
    registry.add(underpass_tit_for_tat::Builtin)?;
    #[cfg(feature = "dht")]
    registry.add(underpass_plugin_dht::Builtin::default())?;
    #[cfg(feature = "lsd")]
    registry.add(underpass_plugin_lsd::Builtin)?;
    #[cfg(feature = "natpmp-upnp")]
    registry.add(underpass_plugin_natpmp_upnp::Builtin)?;
    #[cfg(feature = "tracker")]
    registry.add(underpass_plugin_tracker::Builtin)?;
    #[cfg(feature = "wireguard")]
    registry.add(underpass_plugin_wireguard::Builtin::new(
        Arc::new(super::adapter::Interfaces::default()),
        arg_value(argv, "--wireguard-adapter"),
        arg_value(argv, "--wireguard-conf"),
        arg_value(argv, "--wireguard-endpoint"),
        arg_value(argv, "--wireguard-gateway"),
    ))?;
    #[cfg(feature = "on-complete")]
    registry.add(underpass_on_complete::Builtin::new(
        arg_value(argv, "--on-complete-move"),
        arg_value(argv, "--on-complete-program"),
    ))?;
    #[cfg(feature = "folder-rules")]
    registry.add(underpass_folder_rules::Builtin)?;
    #[cfg(feature = "ip-filter")]
    registry.add(underpass_plugin_ip_filter::Builtin::default())?;
    for (id, on) in Store::plugin_switches(&data_dir().join("session.db")).map_err(|e| e.to_string())? {
        if registry.list().any(|(p, _)| p.id == id) {
            registry.configure(&id, on)?;
        }
    }
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--enable-plugin" | "--disable-plugin" => {
                let id = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires a plugin id"))?;
                if let Some((_, why)) = RETIRED.iter().find(|(retired, _)| retired == id) {
                    underpass_log::warn!("{arg} {id}: {why}");
                    continue;
                }
                registry.configure(id, arg == "--enable-plugin")?;
            }
            "--on-complete-move" | "--on-complete-program" => {
                if args.next().is_none_or(|v| v.starts_with("--")) {
                    return Err(format!("{arg} requires an absolute path"));
                }
                registry.configure("on-complete", true)?;
            }
            "--wireguard-adapter" | "--wireguard-conf" => {
                if args.next().is_none_or(|v| v.starts_with("--")) {
                    return Err(format!("{arg} requires a value"));
                }
                registry.configure("wireguard", true)?;
            }
            "--rpc-port" | "--exit-after" | "--wireguard-endpoint" | "--wireguard-gateway" => {
                args.next();
            }
            _ => {}
        }
    }
    for (flag, id) in [
        ("--no-dht", "dht"),
        ("--no-lsd", "lsd"),
        ("--no-upnp", "natpmp-upnp"),
    ] {
        if argv
            .iter()
            .any(|a| a == flag || a == "--no-external-connectivity")
            && registry.list().any(|(info, _)| info.id == id)
        {
            registry.configure(id, false)?;
        }
    }
    for (off, by) in registry.conflicts() {
        if registry.list().any(|(info, on)| info.id == off && on) {
            underpass_log::info!("plugin {off} is off while {by} is on");
            registry.configure(off, false)?;
        }
    }
    Ok(registry)
}

struct Services<'a> {
    engines: &'a [TorrentHandle],
    store: &'a Store,
    rates: &'a BTreeMap<i64, (u64, u64)>,
    commands: &'a mut VecDeque<Command>,
}

impl Services<'_> {
    fn view<'a>(&self, h: &'a TorrentHandle) -> TorrentView<'a> {
        let (download_rate, upload_rate) = self.rates.get(&h.id).copied().unwrap_or_default();
        TorrentView {
            id: h.id,
            name: &h.name,
            directory: &h.download_dir,
            files: &h.files,
            state: h.state(),
            piece_count: h.piece_count,
            completed_pieces: h.completed_pieces(),
            download_rate,
            upload_rate,
        }
    }
}

struct Reserved {
    _memory: underpass_budget::Reservation,
}
impl underpass_plugin::Reservation for Reserved {}

impl HostServices for Services<'_> {
    fn torrent(&self, id: i64) -> Option<TorrentView<'_>> {
        self.engines
            .iter()
            .find(|h| h.id == id && !h.is_preview())
            .map(|h| self.view(h))
    }
    fn visit_torrents(&self, visit: &mut dyn FnMut(TorrentView<'_>)) {
        for h in self.engines.iter().filter(|h| !h.is_preview()) {
            visit(self.view(h));
        }
    }
    fn submit(&mut self, cmd: Command) -> underpass_plugin::Result<()> {
        if self.commands.len() >= 128 {
            return Err("plugin command queue full".into());
        }
        self.commands.push_back(cmd);
        Ok(())
    }
    fn read(&self, plugin: &str, key: &str) -> underpass_plugin::Result<Option<Vec<u8>>> {
        self.store
            .plugin_setting(plugin, key)
            .map_err(|e| e.to_string())
    }
    fn write(&self, plugin: &str, key: &str, value: &[u8]) -> underpass_plugin::Result<()> {
        self.store
            .set_plugin_setting(plugin, key, value)
            .map_err(|e| e.to_string())
    }
    fn protect(&self, plain: &[u8]) -> underpass_plugin::Result<Vec<u8>> {
        super::secret::protect(plain)
    }
    fn unprotect(&self, sealed: &[u8]) -> underpass_plugin::Result<Vec<u8>> {
        super::secret::unprotect(sealed)
    }
    fn spawn_blocking(&self, job: Box<dyn FnOnce() + Send>) -> underpass_plugin::Result<()> {
        underpass_engine::net::spawn_blocking(job).map_err(|_| "network pool unavailable".into())
    }
    fn reserve(
        &self,
        pool: underpass_plugin::Pool,
        bytes: usize,
    ) -> Option<Box<dyn underpass_plugin::Reservation>> {
        let pool = match pool {
            underpass_plugin::Pool::Blocks => underpass_budget::Pool::Blocks,
            underpass_plugin::Pool::PeerBuffers => underpass_budget::Pool::PeerBuffers,
        };
        Some(Box::new(Reserved {
            _memory: underpass_budget::current().try_reserve(pool, bytes)?,
        }))
    }
    fn log(&self, id: &str, message: &'static str, torrent: Option<&str>, peer: Option<&str>) {
        underpass_log::global().log_sensitive(
            Level::Info,
            torrent,
            peer,
            format_args!("plugin {id}: {message}"),
        );
    }
    fn report_failure(&self, message: String) {
        report_failure(message);
    }
    fn slow(&self, id: &str, op: &str, elapsed: Duration) {
        underpass_log::warn!("plugin {id} {op} took {elapsed:?}");
    }
}

pub(super) struct PluginHost {
    pub(super) registry: Registry,
    commands: VecDeque<Command>,
    previous: BTreeMap<i64, (TorrentState, bool)>,
}

impl PluginHost {
    pub(super) fn new(registry: Registry) -> Self {
        Self {
            registry,
            commands: VecDeque::new(),
            previous: BTreeMap::new(),
        }
    }
    pub(super) fn install(&self, engines: &mut [TorrentHandle], pex: bool) {
        if engines.iter().any(|h| !h.session.policies_installed) {
            // The listener and the µTP socket check the same filters before
            // a handshake is read (PLAN-safety.md S5).
            underpass_engine::guard::set_filters(
                self.registry.extensions().flat_map(|r| r.peer_filters.iter().cloned()).collect(),
            );
        }
        for h in engines.iter_mut().filter(|h| !h.session.policies_installed) {
            // A hybrid is in two swarms, its v1 one and its v2 one (BEP 52):
            // peers reach it, and it is announced, under either hash.
            let v2_swarm = h.v2_swarm();
            h.session.set_v2_swarm(v2_swarm);
            if !h.trackers.is_empty() {
                let urls = h.trackers.clone();
                if let Some(create) = self.registry.extensions().find_map(|r| r.tracker.clone()) {
                    log_torrent(
                        Level::Debug,
                        &h.name,
                        format_args!("has {} tracker(s)", urls.len()),
                    );
                    let mut announcer = create(h.info_hash, client_id(), h.session.config().listen_port, urls);
                    announcer.set_v2_hash(v2_swarm);
                    h.announcer = Some(announcer);
                }
            }
            let piece = self.registry.piece_policy(h.id);
            let choke = self.registry.extensions().find_map(|r| r.choke_policy.clone());
            h.session.engine.set_policies(piece, choke);
            h.session.set_peer_filters(
                self.registry
                    .extensions()
                    .flat_map(|r| r.peer_filters.iter().cloned())
                    .collect(),
            );
            h.session.engine.set_pex_enabled(pex && !h.is_private);
            h.session.policies_installed = true;
        }
    }
    pub(super) fn refresh_panel(&self, store: &Store, p: &mut Publisher) {
        let mut panel = underpass_model::view::PluginPanel::default();
        for (info, enabled) in self.registry.list() {
            let requested = store
                .plugin_setting(info.id, "host.enabled")
                .ok()
                .flatten()
                .map_or(enabled, |v| v == b"on");
            let settings = self
                .registry
                .settings(info.id)
                .iter()
                .map(|s| {
                    let value = store
                        .plugin_setting(info.id, s.key)
                        .ok()
                        .flatten()
                        .and_then(|v| String::from_utf8(v).ok())
                        .unwrap_or_default();
                    underpass_model::view::SettingView {
                        key: s.key.into(),
                        label: s.label.into(),
                        value,
                        browse: match s.kind {
                            underpass_plugin::SettingKind::Text => underpass_model::view::Browse::None,
                            underpass_plugin::SettingKind::File {
                                description,
                                pattern,
                            } => underpass_model::view::Browse::File {
                                description,
                                pattern,
                            },
                            underpass_plugin::SettingKind::Folder => underpass_model::view::Browse::Folder,
                        },
                    }
                })
                .collect();
            panel.plugins.push(underpass_model::view::PluginView {
                id: info.id.into(),
                name: info.name.into(),
                enabled,
                requested,
                switches_live: LIVE_SWITCHES.contains(&info.id),
                settings,
            });
        }
        panel.menus = self.registry.menus().collect();
        panel.column = self.registry.column().map(|(name, _)| name);
        p.plugins = panel;
    }
    pub(super) fn cells(&self, engines: &[TorrentHandle], p: &mut Publisher) {
        p.plugins.cells.clear();
        if let Some((_, plugin)) = self.registry.column() {
            for h in engines.iter().filter(|h| !h.is_preview()) {
                p.plugins.cells.insert(h.id, plugin.cell(h.id));
            }
        }
    }
    pub(super) fn action(
        &mut self,
        command: &Command,
        engines: &mut [TorrentHandle],
        store: &Store,
        p: &mut Publisher,
    ) -> underpass_plugin::Result<String> {
        let mut ctx = Services {
            engines,
            store,
            rates: &p.sampled,
            commands: &mut self.commands,
        };
        let result = match command {
            Command::PluginAction {
                plugin,
                command,
                torrent,
            } => self.registry.command(plugin, command, *torrent, &mut ctx)?,
            Command::SetPluginEnabled { plugin, enabled } => {
                if !self.registry.list().any(|(i, _)| i.id == plugin) {
                    return Err("unknown plugin".into());
                }
                if LIVE_SWITCHES.contains(&plugin.as_str()) {
                    self.registry.switch(plugin, *enabled, &mut ctx)?;
                }
                store
                    .set_plugin_setting(
                        plugin,
                        "host.enabled",
                        if *enabled { b"on" } else { b"off" },
                    )
                    .map_err(|e| e.to_string())?;
                "saved".into()
            }
            Command::SetPluginSetting { plugin, key, value } => {
                self.registry.validate_setting(plugin, key, value)?;
                store
                    .set_plugin_setting(plugin, key, value.as_bytes())
                    .map_err(|e| e.to_string())?;
                self.registry.setting_changed(plugin, key, &mut ctx);
                "saved".into()
            }
            _ => return Err("unknown plugin action".into()),
        };
        for h in engines.iter_mut() {
            h.session
                .engine
                .set_piece_policy(self.registry.piece_policy(h.id));
        }
        p.picking.set_plugin_orders(&self.registry);
        self.refresh_panel(store, p);
        self.cells(engines, p);
        Ok(result)
    }
    /// The folder rule in force, for an add that named no folder.
    pub(super) fn directory_policy(&self) -> Option<Arc<dyn underpass_plugin::DirectoryPolicy>> {
        self.registry.directory_policy()
    }
    pub(super) fn pending(&mut self) -> VecDeque<Command> {
        std::mem::take(&mut self.commands)
    }
    pub(super) fn init(
        &mut self,
        engines: &[TorrentHandle],
        store: &Store,
        publisher: &Publisher,
    ) -> underpass_plugin::Result<()> {
        self.registry.init(&mut Services {
            engines,
            store,
            rates: &publisher.sampled,
            commands: &mut self.commands,
        })
    }
    pub(super) fn observe(
        &mut self,
        engines: &[TorrentHandle],
        store: &Store,
        publisher: &Publisher,
    ) {
        if self.registry.extensions().next().is_none() {
            return;
        }
        let mut ctx = Services {
            engines,
            store,
            rates: &publisher.sampled,
            commands: &mut self.commands,
        };
        self.previous.retain(|id, _| {
            if engines.iter().any(|h| h.id == *id) {
                return true;
            }
            self.registry.event(&Event::Removed(*id), &mut ctx);
            false
        });
        for h in engines.iter().filter(|h| !h.is_preview()) {
            let id = h.id;
            match self.previous.insert(id, (h.state(), h.done)) {
                None => self.registry.event(&Event::Added(id), &mut ctx),
                Some((from, done)) => {
                    if from != h.state() {
                        self.registry.event(
                            &Event::StateChanged {
                                id,
                                from,
                                to: h.state(),
                            },
                            &mut ctx,
                        );
                        if h.state() == TorrentState::Error {
                            self.registry.event(&Event::Error(id), &mut ctx);
                        }
                    }
                    if !done && h.done {
                        self.registry.event(&Event::Completed(id), &mut ctx);
                    }
                }
            }
        }
    }
    pub(super) fn tick(&mut self, engines: &[TorrentHandle], store: &Store, publisher: &Publisher) {
        self.registry.tick(&mut Services {
            engines,
            store,
            rates: &publisher.sampled,
            commands: &mut self.commands,
        });
    }
    pub(super) fn shutdown(
        &mut self,
        engines: &[TorrentHandle],
        store: &Store,
        publisher: &Publisher,
    ) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut ctx = Services {
            engines,
            store,
            rates: &publisher.sampled,
            commands: &mut self.commands,
        };
        self.registry.event(&Event::Exiting, &mut ctx);
        self.registry.shutdown(&mut ctx, deadline);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::storage::{add_magnet, add_parsed, add_torrent_bytes, move_torrent_data, suggested_dir};
    use super::super::torrent::{Run, apply_metadata};
    use underpass_plugin::{HostCtx, Plugin, PluginInfo, Registrar};

    struct Recorder(Arc<std::sync::Mutex<Vec<Event>>>);
    impl Plugin for Recorder {
        fn info(&self) -> PluginInfo {
            PluginInfo {
                id: "test",
                name: "Recorder",
                version: "1",
                default_enabled: true,
            }
        }
        fn init(&mut self, _: &mut Registrar, ctx: &mut HostCtx) -> underpass_plugin::Result<()> {
            ctx.set_setting("seen", b"yes")
        }
        fn on_event(&mut self, event: &Event, _: &mut HostCtx) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    #[cfg(feature = "folder-rules")]
    #[test]
    fn a_folder_rule_places_an_add_that_named_no_folder() {
        let scratch =
            std::env::temp_dir().join(format!("underpass-folder-rule-test-{}", std::process::id()));
        let video = scratch.join("video").display().to_string();
        let fallback = scratch.join("fallback").display().to_string();
        let mut registry = Registry::default();
        registry.add(underpass_folder_rules::Builtin).unwrap();
        registry.configure("folder-rules", true).unwrap();
        let mut host = PluginHost::new(registry);
        let store = Store::open_in_memory().unwrap();
        store
            .set_plugin_setting("folder-rules", "video", video.as_bytes())
            .unwrap();
        let (tx, _rx) = underpass_model::snapshot::snapshot_slot();
        let publisher = Publisher::new(&tx, underpass_engine::Config::shared());
        host.init(&[], &store, &publisher).unwrap();
        let policy = host.directory_policy().expect("the rule is registered");

        // bbb is almost all one .mp4, so the rule sends it to the video folder.
        let raw = include_bytes!("../../../../bbb.torrent");
        let torrent = underpass_core::parse_torrent(raw).unwrap();
        assert_eq!(suggested_dir(Some(&*policy), &torrent), Some(video.clone()));
        assert_eq!(suggested_dir(None, &torrent), None);

        let mut engines = Vec::new();
        add_torrent_bytes(raw, "bbb", &fallback, Some(&*policy), &mut engines, &store, &underpass_engine::Config::shared()).unwrap();
        assert_eq!(engines[0].download_dir, video);
        engines.clear();
        if scratch.exists() {
            std::fs::remove_dir_all(scratch).unwrap();
        }
    }

    #[cfg(feature = "folder-rules")]
    #[test]
    fn a_folder_rule_places_a_magnet_once_its_content_is_known() {
        let scratch =
            std::env::temp_dir().join(format!("underpass-magnet-rule-test-{}", std::process::id()));
        let video = scratch.join("video").display().to_string();
        let fallback = scratch.join("fallback").display().to_string();
        let chosen = scratch.join("chosen").display().to_string();
        let mut registry = Registry::default();
        registry.add(underpass_folder_rules::Builtin).unwrap();
        registry.configure("folder-rules", true).unwrap();
        let mut host = PluginHost::new(registry);
        let settings = Store::open_in_memory().unwrap();
        settings
            .set_plugin_setting("folder-rules", "video", video.as_bytes())
            .unwrap();
        let (tx, _rx) = underpass_model::snapshot::snapshot_slot();
        let publisher = Publisher::new(&tx, underpass_engine::Config::shared());
        host.init(&[], &settings, &publisher).unwrap();
        let policy = host.directory_policy().expect("the rule is registered");

        let torrent =
            underpass_core::parse_torrent(include_bytes!("../../../../bbb.torrent")).unwrap();
        let hash: String = torrent.info_hash.iter().map(|b| format!("{b:02x}")).collect();
        let uri = format!("magnet:?xt=urn:btih:{hash}");
        // Resolve the magnet in a fresh session and say where its data went.
        let resolve = |auto_dir: bool, moved: bool| {
            let store = Store::open_in_memory().unwrap();
            let mut engines = Vec::new();
            let magnet = underpass_core::torrent::parse_magnet(&uri).unwrap();
            let dir = Some(fallback.clone());
            add_magnet(magnet, &uri, &mut engines, &store, &underpass_engine::Config::shared(), -1, dir, auto_dir, None, None);
            assert_eq!(store.list_magnets().unwrap()[0].3, auto_dir);
            if moved {
                move_torrent_data(&mut engines[0], &chosen, &store).unwrap();
            }
            apply_metadata(&mut engines[0], torrent.clone(), &store, Some(&*policy));
            assert_eq!(engines[0].state(), TorrentState::Downloading);
            assert!(store.list_magnets().unwrap().is_empty());
            let saved = store.torrent(engines[0].id).unwrap().download_dir;
            assert_eq!(saved, engines[0].download_dir, "the stored folder matches");
            saved
        };
        assert_eq!(resolve(true, false), video, "no folder named: the rule picks");
        assert_eq!(resolve(false, false), fallback, "a named folder stands");
        assert_eq!(resolve(true, true), chosen, "a folder chosen while waiting stands");
        if scratch.exists() {
            std::fs::remove_dir_all(scratch).unwrap();
        }
    }

    #[test]
    fn lifecycle_and_namespaced_settings() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = Registry::default();
        registry.add(Recorder(events.clone())).unwrap();
        let mut host = PluginHost::new(registry);
        let store = Store::open_in_memory().unwrap();
        let (tx, _rx) = underpass_model::snapshot::snapshot_slot();
        let publisher = Publisher::new(&tx, underpass_engine::Config::shared());
        host.init(&[], &store, &publisher).unwrap();
        assert_eq!(
            store.plugin_setting("test", "seen").unwrap().as_deref(),
            Some(&b"yes"[..])
        );
        assert_eq!(store.plugin_setting("other", "seen").unwrap(), None);
        let mut engines = Vec::new();
        let raw = include_bytes!("../../../../bbb.torrent");
        let torrent = underpass_core::parse_torrent(raw).unwrap();
        let dir = std::env::temp_dir().join(format!("underpass-plugin-test-{}", std::process::id()));
        let id = add_parsed(&torrent, dir.to_str().unwrap(), &mut engines, &store, &underpass_engine::Config::shared()).unwrap();
        let original = engines[0].state();
        host.observe(&engines, &store, &publisher);
        // The derived state follows the run state; a paused torrent is
        // enough to see a change.
        engines[0].run = Run::Paused;
        engines[0].done = true;
        host.observe(&engines, &store, &publisher);
        host.observe(&engines, &store, &publisher);
        engines[0].run = Run::Failed;
        host.observe(&engines, &store, &publisher);
        engines.clear();
        host.observe(&engines, &store, &publisher);
        host.shutdown(&engines, &store, &publisher);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                Event::Added(id),
                Event::StateChanged {
                    id,
                    from: original,
                    to: TorrentState::Paused
                },
                Event::Completed(id),
                Event::StateChanged {
                    id,
                    from: TorrentState::Paused,
                    to: TorrentState::Error
                },
                Event::Error(id),
                Event::Removed(id),
                Event::Exiting
            ]
        );
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
