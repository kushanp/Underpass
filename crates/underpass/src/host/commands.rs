use std::sync::Arc;
use std::time::Duration;
use underpass_core::{FilePriority, TorrentState};
use underpass_log::Level;
use underpass_model::Command;
use underpass_store::Store;
use super::{describe_limit, local_network, log_torrent, release_idle_torrent, report_failure, send_stop_in_background, set_encryption, stop_announce, warn_if_short_of_space};
use super::inbox::wake_engine;
use super::plugins::PluginHost;
use super::run_loop::{FetchedTorrent, Publisher, pending_name_for_path, placeholder_row};
use super::settings::{apply_settings, set_global_limits};
use super::storage::{add_magnet, add_parsed_with_start, add_torrent, change_file_priorities, clear_boundary_cache, move_torrent_data, remove_torrent_data, suggested_dir};
use super::torrent::{Run, TorrentHandle, note_disk_failure, save_limits, set_trackers, start_check, stored_data_ready, usable_preview};

/// Set and save a torrent's speed limits, with its seeding limits as they
/// are now (FR-9).
fn set_speed_limits(h: &mut TorrentHandle, store: &Store, download: Option<u64>, upload: Option<u64>) {
    h.session.set_limits(download, upload);
    save_limits(h, store);
    log_torrent(
        Level::Info,
        &h.name,
        format_args!("limits: download {}, upload {}", describe_limit(download), describe_limit(upload)),
    );
}

pub(super) struct Discovery {
    pub(super) sources: Vec<Box<dyn underpass_plugin::PeerSource>>,
    pub(super) mapper: Option<Box<dyn underpass_plugin::PortMapper>>,
    active: std::collections::BTreeSet<underpass_plugin::InfoHash>,
    pub(super) pex: bool,
}

impl Discovery {
    pub(super) fn new(registry: &underpass_plugin::Registry, pex: bool, config: &underpass_engine::Config) -> Self {
        let port = config.listen_port();
        let sources = registry
            .extensions()
            .filter(|_| underpass_net::stack().ready())
            .filter_map(|r| r.peer_source.clone())
            .map(|f| f(port))
            .collect();
        let mapper = registry.extensions().find_map(|r| r.port_mapper.clone()).map(|f| {
            let (gateway, ip) = local_network();
            f(port, gateway, ip)
        });
        Self {
            sources,
            mapper,
            active: Default::default(),
            pex,
        }
    }
    /// Leave every swarm the torrent is in, so the next poll joins them
    /// afresh, or, for one that is gone, never again.
    pub(super) fn stopped(&mut self, h: &TorrentHandle) {
        for hash in h.swarms() {
            if self.active.remove(&hash) {
                for source in &mut self.sources {
                    source.stopped(hash);
                }
            }
        }
    }
    pub(super) fn poll(&mut self, engines: &mut [TorrentHandle]) {
        if self.sources.is_empty() {
            return;
        }
        let swarms: Vec<_> = engines
            .iter()
            .filter(|h| {
                !h.paused()
                    && !h.is_private
                    && h.state() != TorrentState::Error
                    && h.info_hash != [0; 20]
            })
            .flat_map(|h| {
                let connected = h.session.engine.progress().connected_peers;
                h.swarms().into_iter().map(move |hash| underpass_plugin::Swarm { hash, connected })
            })
            .collect();
        let current: std::collections::BTreeSet<_> = swarms.iter().map(|s| s.hash).collect();
        for source in &mut self.sources {
            for hash in self.active.difference(&current) {
                source.stopped(*hash);
            }
            for hash in current.difference(&self.active) {
                source.started(*hash);
            }
            // Local discovery finds peers on this network by design; any
            // other source may name a local address only if the user allows
            // it (PLAN-safety.md S4).
            let local = source.local();
            source.poll(&swarms, &mut |hash, addr| {
                if let Some(h) = engines
                    .iter_mut()
                    .find(|h| h.info_hash == hash && !h.paused() && !h.is_private)
                {
                    if local {
                        h.session.add_known_peer(addr);
                    } else {
                        h.session.add_discovered_peer(addr);
                    }
                } else if let Some(h) = engines
                    .iter_mut()
                    .find(|h| h.v2_swarm() == Some(hash) && !h.paused() && !h.is_private)
                {
                    // Found in a hybrid's v2 swarm: dial it under that hash.
                    if local {
                        h.session.add_known_v2_peer(addr);
                    } else {
                        h.session.add_discovered_v2_peer(addr);
                    }
                }
            });
        }
        self.active = current;
    }
}

/// Handle one user command. Returns false when the app should exit.
pub(super) fn handle_command(
    cmd: &Command,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    publisher: &mut Publisher,
    disc: &mut Discovery,
    plugins: &mut PluginHost,
    next_magnet_id: &mut i64,
) -> bool {
    match cmd {
        Command::PreviewTorrent { source, preview } => {
            use underpass_model::command::{PreparedTorrent, TorrentSource};
            if !preview.pending() {
                return true;
            }
            match source {
                TorrentSource::Magnet(uri) => match underpass_core::torrent::parse_magnet(uri) {
                    Ok(magnet) => {
                        *next_magnet_id -= 1;
                        add_magnet(
                            magnet,
                            uri,
                            engines,
                            store,
                            &publisher.config,
                            *next_magnet_id,
                            None,
                            false,
                            None,
                            Some(preview.clone()),
                        );
                    }
                    Err(e) => preview.finish(Err(format!("Could not read the magnet link. {e}"))),
                },
                TorrentSource::File(_) | TorrentSource::Url(_) => {
                    let source = source.clone();
                    let reply = preview.clone();
                    let policy = plugins.directory_policy();
                    if underpass_engine::net::spawn_blocking(move || {
                        if !reply.pending() {
                            return;
                        }
                        let raw = match source {
                            TorrentSource::File(path) => std::fs::read(path)
                                .map_err(|e| format!("Could not read the torrent file. {e}")),
                            TorrentSource::Url(url) => underpass_tracker::http::get_torrent_file(&url)
                                .map_err(|e| format!("Could not fetch the torrent file. {e}")),
                            TorrentSource::Magnet(_) => unreachable!(),
                        };
                        reply.finish(raw.and_then(|raw| {
                            underpass_core::parse_torrent(&raw)
                                .map_err(|e| format!("Could not parse the torrent file. {e}"))
                                .and_then(usable_preview)
                                .map(|torrent| PreparedTorrent {
                                    suggested_dir: suggested_dir(policy.as_deref(), &torrent),
                                    torrent: Arc::new(torrent),
                                    peers: Arc::from([]),
                                })
                        }));
                    }).is_err() {
                        preview.finish(Err("Could not queue the torrent preview.".into()));
                    }
                }
            }
        }
        Command::AddReviewedTorrent {
            prepared,
            download_dir,
            start,
            priorities,
            priority,
        } => {
            let torrent = &prepared.torrent;
            match add_parsed_with_start(
                torrent,
                download_dir,
                engines,
                store,
                &publisher.config,
                *start,
                priorities.clone(),
                *priority,
            ) {
                Ok(id) => {
                    if let Some(h) = engines.last_mut().filter(|h| h.id == id) {
                        for &peer in prepared.peers.iter() {
                            h.session.add_known_peer(peer);
                        }
                    }
                    // A folder a rule picked says nothing about where the
                    // next torrent, of some other content, should go.
                    if prepared.suggested_dir.as_deref() != Some(download_dir.as_str()) {
                        publisher.remember_download_dir(store, download_dir);
                    }
                }
                Err(e) => report_failure(format!("Could not add \"{}\": {e}", torrent.name)),
            }
        }
        Command::SetTorrentPriority { id, priority } => {
            if let Some(h) = engines.iter_mut().find(|h| {
                h.id == *id && h.id > 0 && h.priority != *priority
            }) {
                match store.set_torrent_priority(*id, *priority) {
                    Ok(()) => h.priority = *priority,
                    Err(e) => report_failure(format!("Could not change the priority for \"{}\". {e}", h.name)),
                }
            }
        }
        Command::SetTorrentPicking { id, picking } => {
            if let Some(h) = engines.iter().find(|h| h.id == *id && h.id > 0) {
                log_torrent(
                    Level::Info,
                    &h.name,
                    format_args!(
                        "piece picking: order {}, first and last pieces {}, stream {}, super-seed {}",
                        picking.order.as_deref().unwrap_or("default"),
                        picking.first_last.map_or("default", |on| if on { "on" } else { "off" }),
                        picking.stream.map_or("default", |on| if on { "on" } else { "off" }),
                        if picking.super_seed == Some(true) { "on" } else { "off" },
                    ),
                );
                publisher.picking.set_override(store, *id, picking.clone());
            }
        }
        Command::SetPieceDeadline { id, piece, within_ms } => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                h.session
                    .engine
                    .set_piece_deadline(*piece, within_ms.map(Duration::from_millis));
            }
        }
        Command::SetFilePriority { id, priority, .. }
        | Command::SetFilePriorities { id, priority, .. } => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id && h.id > 0) {
                let files = match cmd {
                    Command::SetFilePriority { file, .. } => std::slice::from_ref(file),
                    Command::SetFilePriorities { files, .. } => files.as_slice(),
                    _ => unreachable!(),
                };
                match change_file_priorities(h, store, files, *priority) {
                    Err(e) => report_failure(format!("Could not change file priority. {e}")),
                    // A file that was skipped and is now wanted grows what
                    // is left to write (FR-63).
                    Ok(()) if *priority != FilePriority::DoNotDownload => warn_if_short_of_space(h),
                    Ok(()) => {}
                }
            }
        }
        Command::PluginAction { .. }
        | Command::SetPluginEnabled { .. }
        | Command::SetPluginSetting { .. } => {
            if let Err(e) = plugins.action(cmd, engines, store, publisher) {
                report_failure(e);
            }
        }
        Command::SetDefaultDownloadDir(dir) => {
            publisher.set_default_download_dir(store, dir.as_deref());
        }
        Command::SetEncryption(mode) => set_encryption(store, &publisher.config, *mode),
        Command::ApplySettings {
            settings,
            rpc_token_hash,
        } => apply_settings(store, publisher, settings, rpc_token_hash.as_deref()),
        Command::NewRpcToken { reply } => {
            reply.send(underpass_rpc::Secret::generate().map(|secret| underpass_model::NewToken {
                plaintext: secret.plaintext().to_string(),
                stored_hex: secret.stored_hex(),
            }));
        }
        Command::SetWindowPlacement(placement) => super::settings::save_window_placement(store, *placement),
        Command::CheckForUpdates => publisher.updates.start(true),
        Command::SetWeeklyUpdateCheck(on) => publisher.updates.set_weekly(store, *on),
        Command::ExitRequested => {
            underpass_log::startup!("exit requested");
            return false;
        }
        Command::Start(id) => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                if h.checking() {
                    // It starts once the check ends.
                    h.run = Run::Running;
                    return true;
                }
                if let Err(reason) = stored_data_ready(h) {
                    note_disk_failure(h, store, reason);
                    return true;
                }
                let _ = h.session.engine.take_disk_fault();
                h.run = Run::Running;
                h.reason = None;
                // A restarted torrent asks the DHT for peers on the next tick,
                // so it is findable again (FR-17). It rejoins the LAN announce,
                // which the run loop registers each tick (FR-19).
                disc.stopped(h);
                let _ = store.set_state(h.id, h.state(), None);
                underpass_log::info!("torrent {} started", h.id);
                // Peers dial the gateway's port once one exists (FR-23), so the
                // announcer has to carry it from the start rather than after
                // the first mapping lands.
                if let (Some(a), Some(port)) = (
                    h.announcer.as_mut(),
                    disc.mapper.as_ref().and_then(|m| m.port()),
                ) {
                    a.set_port(port);
                }
            }
        }
        Command::Pause(id) => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                h.run = Run::Paused;
                if h.checking() {
                    // It stays paused once the check ends.
                    return true;
                }
                release_idle_torrent(h);
                let _ = store.set_state(h.id, h.state(), None);
                underpass_log::info!("torrent {} paused", h.id);
            }
        }
        Command::PauseAll => {
            for h in engines.iter_mut().filter(|h| !h.is_preview()) {
                h.run = Run::Paused;
                if h.checking() {
                    continue;
                }
                release_idle_torrent(h);
                let _ = store.set_state(h.id, h.state(), None);
            }
        }
        Command::StartAll => {
            for h in engines.iter_mut().filter(|h| !h.is_preview()) {
                if h.checking() {
                    h.run = Run::Running;
                    continue;
                }
                if let Err(reason) = stored_data_ready(h) {
                    note_disk_failure(h, store, reason);
                    continue;
                }
                let _ = h.session.engine.take_disk_fault();
                h.run = Run::Running;
                disc.stopped(h);
                h.reason = None;
                let _ = store.set_state(h.id, h.state(), None);
            }
        }
        Command::Remove { id, delete_data } => {
            if let Some(pos) = engines.iter().position(|h| h.id == *id) {
                let mut h = engines.remove(pos);
                if let Some(stop) = stop_announce(&mut h) {
                    send_stop_in_background(h.name.clone(), stop);
                }
                // Peers closed and the disk worker done with its pieces, so
                // nothing writes a file back after it is deleted, and no
                // handle keeps one from being deleted.
                h.session.close_all();
                h.store.close_all();
                if *delete_data {
                    // A delete asks first in the window; here the path is the
                    // torrent's own directory (FR-49).
                    underpass_log::info!("deleting data at {}", h.download_dir);
                    if let Err(e) = remove_torrent_data(&h) {
                        report_failure(format!(
                            "Could not delete the data for \"{}\" in {}: {e}",
                            h.name, h.download_dir
                        ));
                    }
                }
                match h.magnet_row() {
                    Some(row) => {
                        let _ = store.remove_magnet(row);
                    }
                    None => {
                        if store.remove_torrent(h.id).is_ok() && h.id > 0 {
                            clear_boundary_cache(h.info_hash);
                        }
                    }
                }
                // Stop announcing a torrent that is gone, so neighbours are not
                // pointed at an infohash nothing is serving (FR-19).
                disc.stopped(&h);
                publisher.picking.set_override(store, h.id, Default::default());
                underpass_log::info!("torrent {} removed", h.id);
            }
        }
        Command::Reverify(id) => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                if h.persisted() {
                    underpass_log::info!("re-verifying torrent {}", h.id);
                    start_check(h);
                }
            }
        }
        Command::SetLimits { id, seeding, download, upload } => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                h.seeding = *seeding;
                set_speed_limits(h, store, *download, *upload);
            }
        }
        Command::SetSpeedLimits { id, download, upload } => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                set_speed_limits(h, store, *download, *upload);
            }
        }
        Command::SetTrackers { id, trackers } => {
            match engines.iter_mut().find(|h| h.id == *id && !h.is_preview()) {
                Some(h) => set_trackers(h, store, trackers),
                // A magnet's id changes when its metadata arrives, which can
                // happen while its trackers are being edited.
                None => report_failure(
                    "The trackers were not changed: the torrent was removed, or a magnet link finished \
                     loading, while they were being edited.".into(),
                ),
            }
        }
        Command::SetGlobalLimits { download, upload } => {
            set_global_limits(store, &publisher.config, *download, *upload);
        }
        Command::SetLocation { id, dir } => {
            if let Some(h) = engines.iter_mut().find(|h| h.id == *id) {
                let dir = dir.trim();
                if h.checking() {
                    log_torrent(
                        Level::Warn,
                        &h.name,
                        format_args!("cannot move while checking"),
                    );
                    report_failure(format!(
                        "\"{}\" is being checked and cannot move until the check finishes.",
                        h.name
                    ));
                } else if !dir.is_empty() {
                    match move_torrent_data(h, dir, store) {
                        Ok(()) => {
                            log_torrent(Level::Info, &h.name, format_args!("moving to {dir}"))
                        }
                        Err(e) => {
                            // The data is where it was and the torrent carries
                            // on there; the reason says why (FR-14, FR-50).
                            h.reason = Some(format!("move failed: {e}"));
                            log_torrent(Level::Error, &h.name, format_args!("move failed: {e}"));
                            report_failure(format!(
                                "Could not move \"{}\" to {dir}: {e}\n\nThe data is still in {}.",
                                h.name, h.download_dir
                            ));
                        }
                    }
                }
            }
        }
        // Adding needs a file chooser, which the window drives; the command
        // arrives with the chosen path already filled in.
        Command::AddTorrent { path, download_dir } => {
            if let Some(dir) = download_dir {
                publisher.remember_download_dir(store, dir);
            }
            // An add that named no folder (the command line, RPC) saves into
            // the folder a plugin's rule picks for its content, else into the
            // default folder when one is set (FR-5).
            let policy = plugins.directory_policy().filter(|_| !names_dir(download_dir));
            let download_dir = &publisher.download_dir_for(download_dir);
            // The row goes up before the file is read, the torrent is parsed,
            // and the first announce blocks: reading a `.torrent` and opening a
            // tracker connection can take seconds, and an empty list in the
            // meantime reads as a dropped click (FR-13 `queued`).
            *next_magnet_id -= 1;
            let placeholder = placeholder_row(*next_magnet_id, &pending_name_for_path(path));
            publisher.begin_pending(engines, placeholder.clone());
            log_torrent(
                Level::Debug,
                &placeholder.name,
                format_args!("adding from {path}"),
            );

            // A new torrent is looked up on the DHT and announced on the LAN
            // by the run loop, which handles every active torrent each tick
            // (FR-17, FR-19).
            let _ = add_torrent(
                path.clone(),
                download_dir.clone(),
                policy.as_deref(),
                engines,
                store,
                &publisher.config,
            );
            publisher.end_pending(engines, placeholder.id);
        }
        Command::AddTorrentUrl { url, download_dir } => {
            if let Some(dir) = download_dir {
                publisher.remember_download_dir(store, dir);
            }
            let routed = !names_dir(download_dir);
            let dir = publisher.download_dir_for(download_dir)
                .unwrap_or_else(underpass_disk::default_download_dir);
            *next_magnet_id -= 1;
            let id = *next_magnet_id;
            let url = url.clone();
            let tx = publisher.fetch_tx.clone();
            if underpass_engine::net::spawn_blocking(move || {
                let result = underpass_tracker::http::get_torrent_file(&url);
                let _ = tx.send(FetchedTorrent { id, dir, routed, result });
                wake_engine();
            }).is_ok() {
                publisher.begin_pending(engines, placeholder_row(id, "Fetching torrent file"));
            } else {
                report_failure("Could not queue the torrent URL for download.".into());
            }
        }
        Command::AddMagnet { uri, download_dir } => {
            if let Some(dir) = download_dir {
                publisher.remember_download_dir(store, dir);
            }
            let auto_dir = !names_dir(download_dir);
            let download_dir = &publisher.download_dir_for(download_dir);
            // The magnet is parsed first: it is a string, so it cannot fail
            // slowly, and its display name is what the placeholder shows.
            match underpass_core::torrent::parse_magnet(uri) {
                Ok(magnet) => {
                    *next_magnet_id -= 1;
                    let placeholder_id = *next_magnet_id;
                    let name = magnet
                        .display_name
                        .clone()
                        .unwrap_or_else(|| "magnet torrent".to_string());
                    let placeholder = placeholder_row(placeholder_id, &name);
                    publisher.begin_pending(engines, placeholder.clone());
                    add_magnet(
                        magnet,
                        uri,
                        engines,
                        store,
                        &publisher.config,
                        placeholder_id,
                        download_dir.clone(),
                        auto_dir,
                        None,
                        None,
                    );
                    // The magnet's row keeps the id the placeholder had, so the
                    // selection survives the transition.
                    publisher.end_pending(engines, placeholder_id);
                }
                Err(e) => report_failure(format!("That is not a usable magnet link: {e}")),
            }
        }
    }
    true
}

/// Whether an add named the folder to save into.
fn names_dir(chosen: &Option<String>) -> bool {
    chosen.as_deref().is_some_and(|dir| !dir.trim().is_empty())
}

impl Drop for Discovery {
    fn drop(&mut self) {
        for source in &mut self.sources {
            source.shutdown();
        }
        if let Some(mapper) = &mut self.mapper {
            mapper.shutdown();
        }
    }
}
