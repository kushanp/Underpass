//! The piece-picking settings: saved, loaded, and given to every torrent's
//! engine (PLAN-picking.md).

use std::collections::BTreeMap;
use std::sync::Arc;
use underpass_log::Level;
use underpass_store::Store;
use super::{log_torrent, report_failure};
use super::torrent::TorrentHandle;
use underpass_core::picking::{ORDER_RAREST, ORDER_SEQUENTIAL};
use underpass_core::{OrderChoice, PickerSettings, TorrentPicking};
use underpass_select::StrategyFactory;

const SETTING_ORDER: &str = "pick.order";
const SETTING_WINDOW: &str = "pick.sequential_window";
const SETTING_RANDOM_FIRST: &str = "pick.random_first";
const SETTING_RANDOM_TIES: &str = "pick.random_ties";
const SETTING_EXACT: &str = "pick.exact_availability";
const SETTING_FIRST_LAST: &str = "pick.first_last";
const SETTING_SPEED_CLASSES: &str = "pick.speed_classes";
const SETTING_FAST_EXTENSION: &str = "pick.fast_extension";
const SETTING_STREAM: &str = "pick.stream";
const SETTING_READ_AHEAD: &str = "pick.read_ahead";
/// Every torrent's override, one per line: the id, a tab, and the override
/// in `TorrentPicking::to_text` form.
const SETTING_OVERRIDES: &str = "pick.torrents";

/// The settings in force and the piece orders there are to choose from.
pub(super) struct Picking {
    pub(super) settings: PickerSettings,
    /// Bumped on every change; a torrent whose session holds an older one is
    /// given the settings again.
    revision: u64,
    /// The built-in orders, then those of enabled plugins.
    factories: Vec<Arc<dyn StrategyFactory>>,
    /// Mixed with a torrent's id for its random order, so it differs from
    /// run to run but not between two applies in one run.
    seed: u64,
    /// What a torrent sets differently, by torrent id. Only non-empty ones.
    overrides: Arc<BTreeMap<i64, TorrentPicking>>,
}

impl Default for Picking {
    fn default() -> Self {
        Self {
            settings: PickerSettings::default(),
            revision: 1,
            factories: underpass_select::strategy::builtin(),
            seed: underpass_select::PickOptions::fresh_seed(),
            overrides: Arc::default(),
        }
    }
}

impl Picking {
    /// The saved settings, with the orders the built-ins and `registry`
    /// offer.
    pub(super) fn load(store: &Store, registry: &underpass_plugin::Registry, config: &underpass_engine::Config) -> Self {
        let mut picking = Self::default();
        let defaults = PickerSettings::default();
        let number = |key, default: u32| {
            store
                .setting_u64(key)
                .ok()
                .flatten()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(default)
        };
        let flag = |key, default: bool| {
            store.setting_u64(key).ok().flatten().map_or(default, |v| v != 0)
        };
        picking.settings = PickerSettings {
            order: store
                .setting_str(SETTING_ORDER)
                .ok()
                .flatten()
                .unwrap_or(defaults.order),
            sequential_window: number(SETTING_WINDOW, defaults.sequential_window),
            random_first: number(SETTING_RANDOM_FIRST, defaults.random_first),
            random_ties: flag(SETTING_RANDOM_TIES, defaults.random_ties),
            exact_availability: flag(SETTING_EXACT, defaults.exact_availability),
            first_last: flag(SETTING_FIRST_LAST, defaults.first_last),
            speed_classes: flag(SETTING_SPEED_CLASSES, defaults.speed_classes),
            fast_extension: flag(SETTING_FAST_EXTENSION, defaults.fast_extension),
            stream: flag(SETTING_STREAM, defaults.stream),
            read_ahead: number(SETTING_READ_AHEAD, defaults.read_ahead),
            // Per torrent only, in the overrides.
            super_seed: false,
        }
        .clamped();
        let text = store.setting_str(SETTING_OVERRIDES).ok().flatten().unwrap_or_default();
        picking.overrides = Arc::new(parse_overrides(&text));
        picking.adopt_sequential_plugin(store);
        picking.set_plugin_orders(registry);
        config.set_fast_extension(picking.settings.fast_extension);
        underpass_log::startup!("piece picking: {}", describe(&picking.settings));
        picking
    }

    /// Take the orders of the plugins enabled now, after a plugin was turned
    /// on or off. Torrents get their order again, since theirs may be gone.
    pub(super) fn set_plugin_orders(&mut self, registry: &underpass_plugin::Registry) {
        let mut factories = underpass_select::strategy::builtin();
        for factory in registry.piece_strategies() {
            if factories.iter().any(|f| f.id() == factory.id()) {
                underpass_log::warn!("piece order {:?} is registered twice; the first is kept", factory.id());
                continue;
            }
            factories.push(factory);
        }
        let ids = |list: &[Arc<dyn StrategyFactory>]| list.iter().map(|f| f.id().to_string()).collect::<Vec<_>>();
        if ids(&factories) != ids(&self.factories) {
            self.factories = factories;
            self.revision += 1;
        }
    }

    /// The orders for the settings dialog's list.
    pub(super) fn orders(&self) -> Vec<OrderChoice> {
        let mut orders: Vec<OrderChoice> = self
            .factories
            .iter()
            .map(|f| OrderChoice {
                id: f.id().to_string(),
                name: f.name().to_string(),
            })
            .collect();
        // An order saved by a plugin that is now off stays listed, so the
        // dialog does not quietly change it.
        if !orders.iter().any(|o| o.id == self.settings.order) {
            orders.push(OrderChoice {
                id: self.settings.order.clone(),
                name: format!("{} (unavailable)", self.settings.order),
            });
        }
        orders
    }

    /// Save `new` and give it to every torrent. Returns false when a value
    /// could not be saved.
    pub(super) fn save(&mut self, store: &Store, new: &PickerSettings, config: &underpass_engine::Config) -> bool {
        let new = new.clone().clamped();
        if new == self.settings {
            return true;
        }
        let results = [
            store.set_setting_str(SETTING_ORDER, &new.order),
            store.set_setting_u64(SETTING_WINDOW, u64::from(new.sequential_window)),
            store.set_setting_u64(SETTING_RANDOM_FIRST, u64::from(new.random_first)),
            store.set_setting_u64(SETTING_RANDOM_TIES, u64::from(new.random_ties)),
            store.set_setting_u64(SETTING_EXACT, u64::from(new.exact_availability)),
            store.set_setting_u64(SETTING_FIRST_LAST, u64::from(new.first_last)),
            store.set_setting_u64(SETTING_SPEED_CLASSES, u64::from(new.speed_classes)),
            store.set_setting_u64(SETTING_FAST_EXTENSION, u64::from(new.fast_extension)),
            store.set_setting_u64(SETTING_STREAM, u64::from(new.stream)),
            store.set_setting_u64(SETTING_READ_AHEAD, u64::from(new.read_ahead)),
        ];
        let saved = results.iter().all(|r| r.is_ok());
        for e in results.into_iter().filter_map(Result::err) {
            underpass_log::warn!("could not save a piece-picking setting: {e}");
        }
        // New connections only: those up keep what they negotiated.
        config.set_fast_extension(new.fast_extension);
        self.settings = new;
        self.revision += 1;
        underpass_log::info!("piece picking: {}", describe(&self.settings));
        saved
    }

    /// Carry over the retired sequential plugin, once: when it was on, each
    /// torrent it ordered (all but those switched off in its column) gets
    /// the Sequential order as its own, unless it already chose an order.
    /// Its eight-piece window is the default window.
    fn adopt_sequential_plugin(&mut self, store: &Store) {
        const PLUGIN: &str = "sequential";
        let flag = |key: &str| store.plugin_setting(PLUGIN, key).ok().flatten();
        if flag("host.enabled").as_deref() != Some(b"on") {
            return;
        }
        let torrents = match store.list_torrents() {
            Ok(torrents) => torrents,
            Err(e) => {
                underpass_log::warn!("could not carry over the sequential plugin: {e}");
                return;
            }
        };
        let mut moved = 0;
        for id in torrents.into_iter().map(|t| t.id) {
            let switched_off = flag(&format!("torrent/{id}")).as_deref() == Some(b"off");
            let current = self.overrides.get(&id).cloned().unwrap_or_default();
            if switched_off || current.order.is_some() {
                continue;
            }
            self.set_override(store, id, TorrentPicking { order: Some(ORDER_SEQUENTIAL.into()), ..current });
            moved += 1;
        }
        // Not "on" any more, so this runs once.
        if let Err(e) = store.set_plugin_setting(PLUGIN, "host.enabled", b"retired") {
            underpass_log::warn!("could not record that the sequential plugin was carried over: {e}");
        }
        underpass_log::startup!(
            "the sequential plugin was retired; {moved} torrent(s) it ordered now use the Sequential piece order"
        );
    }

    /// Every torrent's override, for the window's torrent menu.
    pub(super) fn overrides(&self) -> Arc<BTreeMap<i64, TorrentPicking>> {
        self.overrides.clone()
    }

    /// Set what torrent `id` picks differently, or forget it (an empty
    /// override, or a removed torrent). Saved at once.
    pub(super) fn set_override(&mut self, store: &Store, id: i64, picking: TorrentPicking) {
        if self.overrides.get(&id).unwrap_or(&TorrentPicking::default()) == &picking {
            return;
        }
        let overrides = Arc::make_mut(&mut self.overrides);
        if picking.is_empty() {
            overrides.remove(&id);
        } else {
            overrides.insert(id, picking);
        }
        if let Err(e) = store.set_setting_str(SETTING_OVERRIDES, &overrides_text(overrides)) {
            underpass_log::warn!("could not save a torrent's piece picking: {e}");
            report_failure("The torrent's piece picking could not be saved. It may be lost when Underpass closes.".to_string());
        }
        self.revision += 1;
    }

    /// Give the settings to every torrent that does not have these yet: one
    /// just added or restored, or all of them after a change.
    pub(super) fn install(&self, engines: &mut [TorrentHandle]) {
        for h in engines.iter_mut().filter(|h| h.session.picking_revision != self.revision) {
            let settings = match self.overrides.get(&h.id) {
                Some(o) => o.apply(&self.settings),
                None => self.settings.clone(),
            };
            let wanted = settings.order.as_str();
            let factory = underpass_select::strategy::find(&self.factories, wanted)
                .or_else(|| underpass_select::strategy::find(&self.factories, ORDER_RAREST));
            let Some(factory) = factory else {
                return;
            };
            if factory.id() != wanted {
                log_torrent(
                    Level::Warn,
                    &h.name,
                    format_args!("piece order {wanted:?} is not available; using rarest first"),
                );
            }
            let seed = self.seed ^ (h.id as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            h.session.engine.set_picking(factory.as_ref(), &settings, seed);
            h.session.picking_revision = self.revision;
        }
    }
}

/// The stored overrides, one `id<TAB>override` per line; bad lines are
/// skipped.
fn parse_overrides(text: &str) -> BTreeMap<i64, TorrentPicking> {
    text.lines()
        .filter_map(|line| {
            let (id, rest) = line.split_once('\t')?;
            let picking = TorrentPicking::parse(rest);
            Some((id.trim().parse().ok()?, picking)).filter(|(_, p)| !p.is_empty())
        })
        .collect()
}

fn overrides_text(overrides: &BTreeMap<i64, TorrentPicking>) -> String {
    overrides
        .iter()
        .map(|(id, p)| format!("{id}\t{}\n", p.to_text()))
        .collect()
}

/// The settings as one log line.
fn describe(s: &PickerSettings) -> String {
    format!(
        "order {}, window {}, random first {}, random ties {}, exact availability {}, first and last pieces {}, speed classes {}, fast extension {}, stream {} (read-ahead {})",
        s.order,
        s.sequential_window,
        s.random_first,
        if s.random_ties { "on" } else { "off" },
        if s.exact_availability { "on" } else { "off" },
        if s.first_last { "on" } else { "off" },
        if s.speed_classes { "on" } else { "off" },
        if s.fast_extension { "on" } else { "off" },
        if s.stream { "on" } else { "off" },
        s.read_ahead,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-file torrent named `name`, distinct per name.
    fn torrent(name: &str) -> underpass_core::Torrent {
        let mut raw = format!("d4:infod6:lengthi3e4:name{}:{name}12:piece lengthi16384e6:pieces20:", name.len()).into_bytes();
        raw.extend_from_slice(&underpass_hash::hash_piece_v1(name.as_bytes()));
        raw.extend_from_slice(b"ee");
        underpass_core::parse_torrent(&raw).unwrap()
    }

    #[test]
    fn the_retired_sequential_plugin_becomes_the_sequential_order_once() {
        let store = Store::open_in_memory().unwrap();
        let ids: Vec<i64> = ["a", "b", "c", "d"]
            .iter()
            .map(|n| store.add_torrent(&torrent(n), "C:/dl").unwrap())
            .collect();
        store.set_plugin_setting("sequential", "host.enabled", b"on").unwrap();
        // Switched off in the plugin's column: stays as it is.
        store.set_plugin_setting("sequential", &format!("torrent/{}", ids[1]), b"off").unwrap();
        let mut picking = Picking::default();
        // Already chose an order: kept. Another override: kept beside it.
        picking.set_override(&store, ids[2], TorrentPicking { order: Some(ORDER_RAREST.into()), ..Default::default() });
        picking.set_override(&store, ids[3], TorrentPicking { stream: Some(true), ..Default::default() });

        picking.adopt_sequential_plugin(&store);
        let order = |p: &Picking, id: i64| p.overrides.get(&id).and_then(|o| o.order.clone());
        assert_eq!(order(&picking, ids[0]).as_deref(), Some(ORDER_SEQUENTIAL));
        assert_eq!(order(&picking, ids[1]), None);
        assert_eq!(order(&picking, ids[2]).as_deref(), Some(ORDER_RAREST));
        assert_eq!(order(&picking, ids[3]).as_deref(), Some(ORDER_SEQUENTIAL));
        assert_eq!(picking.overrides[&ids[3]].stream, Some(true));
        assert_eq!(
            parse_overrides(&store.setting_str(SETTING_OVERRIDES).unwrap().unwrap()),
            *picking.overrides,
            "the result is saved"
        );

        // Once: a torrent cleared afterwards is not given the order again.
        picking.set_override(&store, ids[0], TorrentPicking::default());
        picking.adopt_sequential_plugin(&store);
        assert_eq!(order(&picking, ids[0]), None);
    }

    #[test]
    fn nothing_is_carried_over_when_the_plugin_was_off() {
        let store = Store::open_in_memory().unwrap();
        store.add_torrent(&torrent("a"), "C:/dl").unwrap();
        let mut picking = Picking::default();
        picking.adopt_sequential_plugin(&store);
        assert!(picking.overrides.is_empty());
    }

    #[test]
    fn overrides_round_trip_through_their_stored_text() {
        let mut overrides = BTreeMap::new();
        overrides.insert(3, TorrentPicking { order: Some("sequential".into()), ..Default::default() });
        overrides.insert(12, TorrentPicking { first_last: Some(false), stream: Some(true), ..Default::default() });
        assert_eq!(parse_overrides(&overrides_text(&overrides)), overrides);
        assert!(parse_overrides("x\tsequential\t\n7\t\t\n").is_empty(), "bad or empty lines are skipped");
    }

    #[test]
    fn a_missing_saved_order_stays_listed() {
        let mut picking = Picking::default();
        picking.settings.order = "from-a-plugin".into();
        let orders = picking.orders();
        assert_eq!(orders[0].id, ORDER_RAREST);
        assert!(orders.iter().any(|o| o.id == "from-a-plugin" && o.name.contains("unavailable")));
    }
}
