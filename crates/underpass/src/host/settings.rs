use underpass_store::Store;
use super::{DEFAULT_LISTEN_PORT, SETTING_CONNECTIONS, SETTING_DEFAULT_DOWNLOAD_DIR, SETTING_GLOBAL_DOWN, SETTING_GLOBAL_UP, describe_limit, report_failure, set_encryption};
use super::picking::Picking;
use super::rpc::SETTING_RPC_TOKEN_HASH;
use super::run_loop::Publisher;
use underpass_core::{SeedDefaults, Tuning};
use underpass_model::{Settings, SizeUnits, SpeedUnits, ThemeChoice, Units, WindowBehaviour, WindowPlacement};

/// Setting: the port peers connect to (FR-55).
pub(super) const SETTING_LISTEN_PORT: &str = "net.listen_port";
/// Setting: whether the RPC server runs, as 0 or 1 (FR-57).
pub(super) const SETTING_RPC_ENABLED: &str = "rpc.enabled";
/// Setting: the RPC server's loopback port.
pub(super) const SETTING_RPC_PORT: &str = "rpc.port";
/// Setting: the window's colours: system, light or dark.
pub(super) const SETTING_THEME: &str = "ui.theme";
/// Setting: the ratio torrents stop seeding at, unless they say otherwise.
/// Unset or empty is no limit, as for the time (FR-10).
pub(super) const SETTING_SEED_RATIO: &str = "limits.seed_ratio";
/// Setting: the seconds torrents seed for, unless they say otherwise.
pub(super) const SETTING_SEED_SECONDS: &str = "limits.seed_seconds";
/// Setting: whether closing hides the window in the notification area, as 0
/// or 1, rather than exiting (FR-48).
pub(super) const SETTING_CLOSE_TO_TRAY: &str = "ui.close_to_tray";
/// Setting: the same for minimising, rather than the taskbar.
pub(super) const SETTING_MINIMISE_TO_TRAY: &str = "ui.minimise_to_tray";
/// Setting: where the window was, as [`WindowPlacement::to_text`].
const SETTING_WINDOW_PLACEMENT: &str = "ui.window_placement";
/// Setting: how sizes are shown: windows, binary or decimal.
pub(super) const SETTING_SIZE_UNITS: &str = "ui.size_units";
/// Setting: how speeds are shown: size (as sizes are) or bits.
pub(super) const SETTING_SPEED_UNITS: &str = "ui.speed_units";

/// Take the listening port from the settings, before anything uses it. It is
/// read once at startup, because the trackers, the DHT and the port mapping
/// are all told this number (FR-41).
pub(super) fn apply_listen_port_setting(store: &Store, config: &underpass_engine::Config) {
    let port = saved_port(store, SETTING_LISTEN_PORT, DEFAULT_LISTEN_PORT);
    config.set_listen_port(port);
    underpass_log::startup!("listen port: {port}");
}

/// A saved port, or `default` when none is saved or it is not a usable one.
fn saved_port(store: &Store, key: &str, default: u16) -> u16 {
    store
        .setting_u64(key)
        .ok()
        .flatten()
        .and_then(|v| u16::try_from(v).ok())
        .filter(|p| *p != 0)
        .unwrap_or(default)
}

/// The settings that are only read at startup, as last saved. The others
/// are read back from where they are in force.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SavedOptions {
    pub(super) listen_port: u16,
    pub(super) rpc_enabled: bool,
    pub(super) rpc_port: u16,
    pub(super) rpc_token_set: bool,
    pub(super) theme: ThemeChoice,
    pub(super) window: WindowBehaviour,
    pub(super) units: Units,
    pub(super) seeding: SeedDefaults,
}

impl SavedOptions {
    pub(super) fn load(store: &Store) -> Self {
        let text = |key| store.setting_str(key).ok().flatten();
        Self {
            listen_port: saved_port(store, SETTING_LISTEN_PORT, DEFAULT_LISTEN_PORT),
            rpc_enabled: store.setting_u64(SETTING_RPC_ENABLED).ok().flatten() == Some(1),
            rpc_port: saved_port(store, SETTING_RPC_PORT, underpass_rpc::DEFAULT_PORT),
            rpc_token_set: text(SETTING_RPC_TOKEN_HASH)
                .is_some_and(|hex| underpass_rpc::Secret::from_stored_hex(&hex).is_some()),
            theme: text(SETTING_THEME)
                .and_then(|s| ThemeChoice::parse(&s))
                .unwrap_or_default(),
            window: WindowBehaviour {
                close_to_tray: store.setting_u64(SETTING_CLOSE_TO_TRAY).ok().flatten() != Some(0),
                minimise_to_tray: store.setting_u64(SETTING_MINIMISE_TO_TRAY).ok().flatten() != Some(0),
            },
            units: Units {
                size: text(SETTING_SIZE_UNITS)
                    .and_then(|s| SizeUnits::parse(&s))
                    .unwrap_or_default(),
                speed: text(SETTING_SPEED_UNITS)
                    .and_then(|s| SpeedUnits::parse(&s))
                    .unwrap_or_default(),
            },
            seeding: SeedDefaults {
                ratio: text(SETTING_SEED_RATIO)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|r| r.is_finite() && *r > 0.0),
                seconds: store.setting_u64(SETTING_SEED_SECONDS).ok().flatten().filter(|s| *s > 0),
            },
        }
    }
}

/// Where the window was last, if that is known.
pub(super) fn saved_window_placement(store: &Store) -> Option<WindowPlacement> {
    store.setting_str(SETTING_WINDOW_PLACEMENT).ok().flatten().and_then(|s| WindowPlacement::parse(&s))
}

/// Store where the window is. Failing costs only the position, so it is
/// logged and not shown.
pub(super) fn save_window_placement(store: &Store, placement: WindowPlacement) {
    if let Err(e) = store.set_setting_str(SETTING_WINDOW_PLACEMENT, &placement.to_text()) {
        underpass_log::warn!("could not save the window position: {e}");
    }
}

/// The saved default download folder, if one is set.
pub(super) fn saved_default_download_dir(store: &Store) -> Option<String> {
    store
        .setting_str(SETTING_DEFAULT_DOWNLOAD_DIR)
        .ok()
        .flatten()
        .filter(|d| !d.trim().is_empty())
}

/// The settings as the settings dialog shows them (FR-56).
pub(super) fn settings_snapshot(
    options: &SavedOptions,
    default_download_dir: Option<String>,
    picking: &Picking,
    config: &underpass_engine::Config,
) -> Settings {
    let (download_limit, upload_limit) = config.limits().rates();
    let connections = underpass_budget::current().limit(underpass_budget::Pool::Connections);
    Settings {
        default_download_dir,
        download_limit,
        upload_limit,
        seeding: options.seeding,
        encryption: config.encryption(),
        listen_port: options.listen_port,
        max_connections: u32::try_from(connections).unwrap_or(u32::MAX),
        rpc_enabled: options.rpc_enabled,
        rpc_port: options.rpc_port,
        rpc_token_set: options.rpc_token_set,
        theme: options.theme,
        window: options.window,
        units: options.units,
        picking: picking.settings.clone(),
        orders: picking.orders(),
        tuning: current_tuning(),
    }
}

/// Whether the RPC server runs and on which port: the saved settings, unless
/// `--rpc`, `--no-rpc` or `--rpc-port` say otherwise for this run (FR-62).
pub(super) fn rpc_plan(store: &Store, flag: Option<bool>, port: Option<u16>) -> (bool, u16) {
    let saved = SavedOptions::load(store);
    (
        flag.unwrap_or(saved.rpc_enabled),
        port.unwrap_or(saved.rpc_port),
    )
}

/// Save the global speed limits and put them in force (FR-9).
pub(super) fn set_global_limits(
    store: &Store,
    config: &underpass_engine::Config,
    download: Option<u64>,
    upload: Option<u64>,
) {
    let _ = store.set_setting_u64(SETTING_GLOBAL_DOWN, download.unwrap_or(0));
    let _ = store.set_setting_u64(SETTING_GLOBAL_UP, upload.unwrap_or(0));
    config.limits().set(download, upload);
    underpass_log::info!(
        "global limits: download {}, upload {}",
        describe_limit(download),
        describe_limit(upload)
    );
}

/// Save what the settings dialog sent and apply what can change while
/// running (FR-56). Only what differs from the current settings is touched.
pub(super) fn apply_settings(
    store: &Store,
    publisher: &mut Publisher,
    new: &Settings,
    rpc_token_hash: Option<&str>,
) {
    let mut options = publisher
        .options
        .unwrap_or_else(|| SavedOptions::load(store));
    let old = settings_snapshot(
        &options,
        publisher.default_download_dir.clone(),
        &publisher.picking,
        &publisher.config,
    );
    let failed = std::cell::Cell::new(false);
    let save = |result: Result<(), underpass_store::StoreError>| {
        if let Err(e) = result {
            underpass_log::warn!("could not save a setting: {e}");
            failed.set(true);
        }
    };

    if new.default_download_dir != old.default_download_dir {
        publisher.set_default_download_dir(store, new.default_download_dir.as_deref());
    }
    if (new.download_limit, new.upload_limit) != (old.download_limit, old.upload_limit) {
        set_global_limits(store, &publisher.config, new.download_limit, new.upload_limit);
    }
    if new.encryption != old.encryption {
        set_encryption(store, &publisher.config, new.encryption);
    }
    if new.max_connections != old.max_connections {
        let applied = underpass_budget::current().set_limit(
            underpass_budget::Pool::Connections,
            u64::from(new.max_connections),
        );
        save(store.set_setting_u64(SETTING_CONNECTIONS, applied));
        underpass_log::info!("maximum connections set to {applied}");
    }
    if new.listen_port != old.listen_port {
        save(store.set_setting_u64(SETTING_LISTEN_PORT, u64::from(new.listen_port)));
        options.listen_port = new.listen_port;
        underpass_log::info!(
            "listen port set to {}; this run stays on {}",
            new.listen_port,
            publisher.config.listen_port()
        );
    }
    if new.rpc_enabled != old.rpc_enabled {
        save(store.set_setting_u64(SETTING_RPC_ENABLED, u64::from(new.rpc_enabled)));
        options.rpc_enabled = new.rpc_enabled;
        underpass_log::info!(
            "RPC turned {} for the next start",
            if new.rpc_enabled { "on" } else { "off" }
        );
    }
    if new.rpc_port != old.rpc_port {
        save(store.set_setting_u64(SETTING_RPC_PORT, u64::from(new.rpc_port)));
        options.rpc_port = new.rpc_port;
        underpass_log::info!("RPC port set to {} for the next start", new.rpc_port);
    }
    if let Some(hex) = rpc_token_hash {
        // Only a well-formed hash is kept: a bad one would lock every caller out.
        if underpass_rpc::Secret::from_stored_hex(hex).is_some() {
            save(store.set_setting_str(SETTING_RPC_TOKEN_HASH, hex.trim()));
            options.rpc_token_set = true;
            underpass_log::info!("a new RPC token was saved for the next start");
        } else {
            underpass_log::warn!("the new RPC token was malformed; the saved one is kept");
            failed.set(true);
        }
    }
    if new.theme != old.theme {
        save(store.set_setting_str(SETTING_THEME, new.theme.as_str()));
        options.theme = new.theme;
    }
    if new.window != old.window {
        save(store.set_setting_u64(SETTING_CLOSE_TO_TRAY, u64::from(new.window.close_to_tray)));
        save(store.set_setting_u64(SETTING_MINIMISE_TO_TRAY, u64::from(new.window.minimise_to_tray)));
        options.window = new.window;
    }
    if new.seeding != old.seeding {
        save(store.set_setting_str(SETTING_SEED_RATIO, &new.seeding.ratio.map_or_else(String::new, |r| r.to_string())));
        save(store.set_setting_u64(SETTING_SEED_SECONDS, new.seeding.seconds.unwrap_or(0)));
        options.seeding = new.seeding;
        underpass_log::info!("default seeding limits: {:?}", new.seeding);
    }
    if new.units != old.units {
        // The window puts them in force when it takes the next snapshot, so
        // it can tell that everything shown has to be repainted.
        save(store.set_setting_str(SETTING_SIZE_UNITS, new.units.size.as_str()));
        save(store.set_setting_str(SETTING_SPEED_UNITS, new.units.speed.as_str()));
        options.units = new.units;
    }
    if new.picking != old.picking && !publisher.picking.save(store, &new.picking, &publisher.config) {
        failed.set(true);
    }
    if new.tuning != old.tuning {
        for t in &underpass_core::tuning::ALL {
            let value = new.tuning.get(t);
            if value != old.tuning.get(t) {
                save(store.set_setting_u64(t.key, value));
                underpass_log::info!("{} set to {} {}", t.key, t.shown(value), t.unit);
            }
        }
        apply_tuning(&new.tuning);
    }
    publisher.options = Some(options);
    if failed.get() {
        report_failure("Some settings could not be saved. They may be lost when Underpass closes.".to_string());
    }
}

/// The saved advanced values: each key's saved value held to its bounds, or
/// its default when none is saved ([`underpass_core::tuning`]).
pub(super) fn load_tuning(store: &Store) -> Tuning {
    let mut tuning = Tuning::default();
    for t in &underpass_core::tuning::ALL {
        if let Ok(Some(v)) = store.setting_u64(t.key) {
            if t.clamp(v) != v {
                underpass_log::warn!("{} = {v} is outside {}..={}; using {}", t.key, t.min, t.max, t.clamp(v));
            }
            tuning.set(t, v);
        }
    }
    tuning
}

/// The advanced values in force now.
pub(super) fn current_tuning() -> Tuning {
    use underpass_budget::Pool;
    use underpass_core::tuning::*;
    let budget = underpass_budget::current();
    let (every, bytes) = underpass_disk::worker::sync_policy();
    let mut tuning = Tuning::default();
    tuning.set(&BLOCK_POOL, budget.limit(Pool::Blocks));
    tuning.set(&PEER_BUFFERS, budget.limit(Pool::PeerBuffers));
    tuning.set(&SEND_BUFFER, underpass_engine::link::send_buffer() as u64);
    tuning.set(&HALF_OPEN, underpass_engine::session::max_half_open() as u64);
    tuning.set(&UTP, u64::from(underpass_engine::udp::mode()));
    tuning.set(&BAN_STRIKES, u64::from(underpass_engine::reputation::strikes()));
    tuning.set(&BAN_BAD_PEERS, u64::from(underpass_engine::reputation::enabled()));
    tuning.set(&SYNC_SECONDS, every.as_secs());
    tuning.set(&SYNC_BYTES, bytes);
    tuning.set(&CONNS_PER_IP, u64::from(underpass_engine::guard::conns_per_ip()));
    tuning.set(&INBOUND_PER_IP, u64::from(underpass_engine::guard::inbound_per_ip()));
    tuning.set(&ACCEPTS_PER_MINUTE, u64::from(underpass_engine::guard::accepts_per_minute()));
    tuning.set(&LOCAL_PEERS, u64::from(underpass_engine::guard::local_peers()));
    tuning.set(&BAN_VIOLATIONS, u64::from(underpass_engine::reputation::violations()));
    tuning.set(&BAN_IPV6_PREFIX, u64::from(underpass_engine::reputation::ipv6_prefix()));
    tuning.set(&DHT_RESTRICT_IPS, u64::from(underpass_dht::secure::restrict_ips()));
    tuning.set(&DHT_ENFORCE_NODE_ID, u64::from(underpass_dht::secure::enforce_node_id()));
    tuning
}

/// Put the advanced values in force. Every one applies at once: the pools
/// to the next reservation, the send buffer to each connection's next
/// write, the dial limit to the next tick, the sync policy to the next sync.
pub(super) fn apply_tuning(tuning: &Tuning) {
    use underpass_budget::Pool;
    use underpass_core::tuning::*;
    let budget = underpass_budget::current();
    budget.set_limit(Pool::Blocks, tuning.get(&BLOCK_POOL));
    budget.set_limit(Pool::PeerBuffers, tuning.get(&PEER_BUFFERS));
    underpass_engine::link::set_send_buffer(tuning.get(&SEND_BUFFER));
    underpass_engine::session::set_max_half_open(tuning.get(&HALF_OPEN));
    underpass_engine::udp::set_mode(tuning.get(&UTP) as u8);
    underpass_engine::reputation::set_strikes(tuning.get(&BAN_STRIKES));
    underpass_engine::reputation::set_enabled(tuning.get(&BAN_BAD_PEERS) != 0);
    underpass_disk::worker::set_sync_policy(tuning.get(&SYNC_SECONDS), tuning.get(&SYNC_BYTES));
    underpass_engine::guard::set_conns_per_ip(tuning.get(&CONNS_PER_IP));
    underpass_engine::guard::set_inbound_per_ip(tuning.get(&INBOUND_PER_IP));
    underpass_engine::guard::set_accepts_per_minute(tuning.get(&ACCEPTS_PER_MINUTE));
    underpass_engine::guard::set_local_peers(tuning.get(&LOCAL_PEERS) != 0);
    underpass_engine::reputation::set_violations(tuning.get(&BAN_VIOLATIONS));
    underpass_engine::reputation::set_ipv6_prefix(tuning.get(&BAN_IPV6_PREFIX));
    underpass_dht::secure::set_restrict_ips(tuning.get(&DHT_RESTRICT_IPS) != 0);
    underpass_dht::secure::set_enforce_node_id(tuning.get(&DHT_ENFORCE_NODE_ID) != 0);
}

#[cfg(test)]
mod tuning_tests {
    use underpass_core::tuning::*;

    /// The table is where the defaults live; the budget keeps its own copy.
    #[test]
    fn the_defaults_match_the_crates() {
        let limits = underpass_budget::Limits::default();
        assert_eq!(BLOCK_POOL.default, limits.blocks);
        assert_eq!(PEER_BUFFERS.default, limits.peer_buffers);
        assert_eq!(BLOCK_POOL.min, underpass_budget::BLOCKS_FLOOR);
        assert_eq!(PEER_BUFFERS.min, underpass_budget::PEER_BUFFERS_FLOOR);
        assert_eq!(underpass_engine::session::MAX_HALF_OPEN as u64, HALF_OPEN.default);
        assert_eq!(underpass_disk::worker::SYNC_BYTES, SYNC_BYTES.default);
        assert_eq!(underpass_engine::reputation::strikes() as u64, BAN_STRIKES.default);
        assert_eq!(underpass_engine::reputation::enabled(), BAN_BAD_PEERS.default != 0);
        assert_eq!(underpass_engine::guard::conns_per_ip() as u64, CONNS_PER_IP.default);
        assert_eq!(underpass_engine::guard::inbound_per_ip() as u64, INBOUND_PER_IP.default);
        assert_eq!(underpass_engine::guard::accepts_per_minute() as u64, ACCEPTS_PER_MINUTE.default);
        assert_eq!(underpass_engine::guard::local_peers(), LOCAL_PEERS.default != 0);
        assert_eq!(underpass_engine::reputation::violations() as u64, BAN_VIOLATIONS.default);
        assert_eq!(underpass_engine::reputation::ipv6_prefix() as u64, BAN_IPV6_PREFIX.default);
        assert_eq!(underpass_dht::secure::restrict_ips(), DHT_RESTRICT_IPS.default != 0);
        assert_eq!(underpass_dht::secure::enforce_node_id(), DHT_ENFORCE_NODE_ID.default != 0);
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn the_window_placement_is_saved_and_nonsense_is_ignored() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(saved_window_placement(&store), None);
        for maximised in [false, true] {
            let placement = WindowPlacement { x: -7, y: 20, width: 1200, height: 700, dpi: 120, maximised };
            save_window_placement(&store, placement);
            assert_eq!(saved_window_placement(&store), Some(placement));
        }
        for bad in ["", "1,2,3", "1,2,0,700,96,0", "1,2,800,700,96,5", "a,b,c,d,e,f"] {
            store.set_setting_str(SETTING_WINDOW_PLACEMENT, bad).unwrap();
            assert_eq!(saved_window_placement(&store), None, "{bad:?}");
        }
    }

    #[test]
    fn units_default_to_windows_style_and_are_saved() {
        let store = Store::open_in_memory().unwrap();
        let options = SavedOptions::load(&store);
        assert_eq!(options.units, Units { size: SizeUnits::Windows, speed: SpeedUnits::SameAsSize });

        let mut publisher = Publisher::new(None, underpass_engine::Config::shared());
        let mut new = settings_snapshot(&options, None, &publisher.picking, &publisher.config);
        new.units = Units { size: SizeUnits::Decimal, speed: SpeedUnits::Bits };
        assert_eq!(options.window, WindowBehaviour { close_to_tray: true, minimise_to_tray: true });
        new.window = WindowBehaviour { close_to_tray: false, minimise_to_tray: true };
        new.seeding = SeedDefaults { ratio: Some(1.25), seconds: Some(5400) };
        apply_settings(&store, &mut publisher, &new, None);
        assert_eq!(SavedOptions::load(&store).seeding, new.seeding);
        assert_eq!(SavedOptions::load(&store).window, new.window);
        assert_eq!(publisher.options.unwrap().units, new.units);
        assert_eq!(options.seeding, SeedDefaults::default(), "no limit until one is set");
        assert_eq!(SavedOptions::load(&store).units, new.units);

        store.set_setting_str(SETTING_SIZE_UNITS, "furlongs").unwrap();
        assert_eq!(SavedOptions::load(&store).units.size, SizeUnits::Windows);
    }
}
