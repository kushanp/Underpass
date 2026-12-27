use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use underpass_core::{FilePriority, TorrentPriority, TorrentState};
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::TorrentEngine;
use underpass_log::Level;
use underpass_store::Store;
use super::{client_id, data_dir, log_torrent, new_session, next_handle_key, report_failure, tracker_urls, warn_if_short_of_space};
use super::inbox::wake_engine;
use super::run_loop::{absorb_durable, record_durable};
use super::torrent::{CheckDone, Outcome, Run, Stage, TorrentHandle, active_state, check_channel, disk_turn, geometry_of};

/// Delete a torrent's files, refusing to remove a directory that is not
/// clearly the torrent's own (FR-6, FR-49).
pub(super) fn remove_torrent_data(h: &TorrentHandle) -> std::io::Result<()> {
    if h.files.is_empty() {
        return Ok(());
    }
    for f in h.files.iter() {
        let path = Path::new(&h.download_dir).join(f);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
    }
    remove_empty_dirs(Path::new(&h.download_dir), &h.file_dirs);
    Ok(())
}

/// Remove a torrent's now-empty sub-directories under `root`, deepest first.
/// A directory that still holds anything is left alone.
pub(super) fn remove_empty_dirs(root: &Path, file_dirs: &[String]) {
    let mut dirs: Vec<&String> = file_dirs.iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches(['/', '\\']).count()));
    dirs.dedup();
    for d in dirs {
        // Every ancestor up to the root may have emptied too.
        let mut path = root.join(d);
        while path.starts_with(root) && path != root {
            if std::fs::remove_dir(&path).is_err() {
                break;
            }
            match path.parent() {
                Some(parent) => path = parent.to_path_buf(),
                None => break,
            }
        }
    }
}

/// Move a torrent's data to `new_dir` and carry on from there (FR-8, FR-9).
///
/// The checks that can fail at once happen here; the files themselves move
/// on the check thread ([`start_move`]). Each file is renamed when the volume
/// allows, which is instant and cannot half-happen. Across volumes it is
/// copied instead, the copy is re-verified against the piece hashes, and only
/// then is the source deleted, so the data exists intact in at least one
/// place throughout. Any failure puts everything back. Changing only the
/// stored path, as this once did, left new pieces going to the old folder
/// while a restart looked in the new one.
pub(super) fn move_torrent_data(
    h: &mut TorrentHandle,
    new_dir: &str,
    store: &Store,
) -> Result<(), String> {
    let old_root = PathBuf::from(&h.download_dir);
    let new_root = PathBuf::from(new_dir);
    if old_root == new_root {
        return Ok(());
    }

    // A magnet still resolving has nothing on disk: only where it will go.
    if h.state() == TorrentState::Metadata || h.files.is_empty() {
        h.download_dir = new_dir.to_string();
        h.auto_dir = false;
        if let Some(row) = h.magnet_row() {
            let _ = store.set_magnet_dir(row, new_dir);
        }
        return Ok(());
    }

    // Never overwrite something already at the destination.
    for f in h.files.iter() {
        let dst = new_root.join(f);
        if dst.exists() {
            return Err(format!("{} already exists there", dst.display()));
        }
    }

    start_move(h, old_root, new_root);
    Ok(())
}

/// A file moved or copied by [`relocate_files`]: (source, destination,
/// copied rather than renamed).
pub(super) type Relocated = Vec<(PathBuf, PathBuf, bool)>;

/// Put back what [`relocate_files`] did, newest first.
pub(super) fn undo_relocation(moved: &Relocated) {
    for (src, dst, copied) in moved.iter().rev() {
        if *copied {
            let _ = std::fs::remove_file(dst);
        } else {
            let _ = std::fs::rename(dst, src);
        }
    }
}

/// Move each of `files` from `old_root` to `new_root`, renaming where the
/// volume allows and copying where it does not (FR-8).
///
/// On failure everything already moved is put back, and the error says
/// which file stopped it.
pub(super) fn relocate_files(
    files: &[String],
    old_root: &Path,
    new_root: &Path,
) -> Result<Relocated, String> {
    let mut moved: Relocated = Vec::new();
    for f in files {
        let src = old_root.join(f);
        if !src.exists() {
            // A file no piece has touched yet is created where it belongs
            // later (FR-4).
            continue;
        }
        let dst = new_root.join(f);
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                undo_relocation(&moved);
                return Err(format!("cannot create {}: {e}", parent.display()));
            }
        }
        if std::fs::rename(&src, &dst).is_ok() {
            moved.push((src, dst, false));
            continue;
        }
        // Another volume: copy, and check the length made it across.
        let copied = std::fs::copy(&src, &dst).and_then(|n| {
            let want = std::fs::metadata(&src)?.len();
            if n == want {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("copied {n} of {want} bytes")))
            }
        });
        if let Err(e) = copied {
            let _ = std::fs::remove_file(&dst);
            undo_relocation(&moved);
            return Err(format!("cannot copy {}: {e}", src.display()));
        }
        moved.push((src, dst, true));
    }
    Ok(moved)
}

/// What a move needs off the engine thread.
pub(super) struct MoveJob {
    pub(super) files: Vec<String>,
    pub(super) file_dirs: Vec<String>,
    pub(super) old_root: PathBuf,
    pub(super) new_root: PathBuf,
    pub(super) piece_store: Arc<PieceStore>,
    pub(super) present: Vec<bool>,
    pub(super) hashes: underpass_hash::PieceHashes,
}

/// Do a move: relocate the files, verify any copy against the piece hashes,
/// and only then delete the sources (FR-8, FR-9). Any failure puts every
/// file back where it was.
pub(super) fn run_move(job: &MoveJob) -> Result<(), String> {
    // A file the user already deleted must stop the torrent, not be treated
    // as a source the move can skip.
    job.piece_store
        .probe_have(
            job.present.contains(&true),
            |piece| job.present.get(piece as usize).copied().unwrap_or(false),
            usize::MAX,
            true,
        )
        .map_err(|e| e.to_string())?;
    let moved = relocate_files(&job.files, &job.old_root, &job.new_root)?;
    // A copy is only trusted once its pieces hash correctly (FR-9).
    if moved.iter().any(|(_, _, copied)| *copied) {
        let failure = match job.piece_store.at_root(job.new_root.clone()) {
            Ok(store) => {
                let verdict = underpass_disk::reverify(&store, &job.present, &job.hashes);
                store.close_all();
                match verdict {
                    Ok(bad) if bad.is_empty() => None,
                    Ok(bad) => Some(format!(
                        "{} piece(s) did not verify after copying",
                        bad.len()
                    )),
                    Err(e) => Some(format!("cannot verify the copy: {e}")),
                }
            }
            Err(e) => Some(format!("cannot open the copy: {e}")),
        };
        if let Some(why) = failure {
            undo_relocation(&moved);
            return Err(why);
        }
        for (src, _, copied) in &moved {
            if *copied {
                let _ = std::fs::remove_file(src);
            }
        }
    }
    remove_empty_dirs(&job.old_root, &job.file_dirs);
    Ok(())
}

/// Move a torrent's data on the check thread, the way a re-verify runs
/// (FR-8, NFR-13).
///
/// A move across drives copies every byte and then hashes the copy, which
/// froze the engine thread, every other torrent and the window for the whole
/// copy. The torrent is paused and shown as checking meanwhile; the result
/// is applied by [`collect_checks`], and on failure the data is still where
/// it was.
pub(super) fn start_move(h: &mut TorrentHandle, old_root: PathBuf, new_root: PathBuf) {
    h.stage = Stage::Checking;
    if h.run != Run::Running {
        h.run = Run::Paused;
    }
    // Release every handle on the old files first: Windows will not rename
    // or delete a file that is open.
    h.session.close_all();
    absorb_durable(h);
    h.store.close_all();
    h.reason = Some(format!("moving to {}", new_root.display()));
    let job = MoveJob {
        files: h.files.to_vec(),
        file_dirs: h.file_dirs.clone(),
        old_root,
        new_root: new_root.clone(),
        piece_store: h.store.clone(),
        present: h.session.engine.stored().to_vec(),
        hashes: h.session.engine.hashes().clone(),
    };
    let key = h.key;
    let done = check_channel().0.clone();
    let spawned = std::thread::Builder::new()
        .name("underpass-move".into())
        .spawn(move || {
            let _turn = disk_turn();
            let result = run_move(&job);
            let _ = done.send(CheckDone {
                key,
                outcome: Outcome::Moved {
                    to: new_root,
                    result,
                },
            });
            wake_engine();
        });
    if let Err(e) = spawned {
        let _ = check_channel().0.send(CheckDone {
            key,
            outcome: Outcome::Moved {
                to: PathBuf::new(),
                result: Err(format!("cannot start the move: {e}")),
            },
        });
    }
}

/// Rebuild a torrent's piece store, engine, and session on `root`, keeping
/// its verified pieces and the peers it knows (FR-9).
pub(super) fn rebuild_session(h: &mut TorrentHandle, root: PathBuf) -> Result<(), String> {
    let piece_store = h.store.at_root(root)
        .map_err(|e| format!("cannot open the data directory: {e}"))?;
    install_piece_store(h, Arc::new(piece_store), &[]);
    Ok(())
}

/// Give a torrent a new piece store and engine, keeping its stored pieces
/// except those in `forget`.
fn install_piece_store(h: &mut TorrentHandle, piece_store: Arc<PieceStore>, forget: &[std::ops::Range<usize>]) {
    // The old engine's pieces still with the disk worker are finished first:
    // dropping the engine would drop their answers.
    h.session.engine.settle_disk(underpass_engine::DISK_SETTLE);
    absorb_durable(h);
    let mut stored = h.session.engine.stored().to_vec();
    for range in forget {
        stored[range.clone()].fill(false);
    }
    let engine = TorrentEngine::new(
        piece_store.clone(),
        piece_store.geometry(),
        h.info_hash,
        h.session.engine.v1_hashes().to_vec(),
        client_id(),
    )
    .with_v2_hashes(h.session.engine.hashes().v2.to_vec());
    let known: Vec<SocketAddr> = h.session.known_peers().to_vec();
    let (down, up) = h.session.limits();
    let config = h.session.shared().clone();
    let mut session = new_session(engine, &config);
    session.inherit_counters(&h.session);
    session.set_limits(down, up);
    session.engine.seed_have(&stored);
    session.set_metadata_size(h.info_size);
    for addr in known {
        session.add_known_peer(addr);
    }
    h.session = session;
    h.store = piece_store;
}

pub(super) fn boundary_cache(info_hash: [u8; 20]) -> PathBuf {
    let name: String = info_hash.iter().map(|byte| format!("{byte:02x}")).collect();
    data_dir().join("piece-cache").join(name)
}

pub(super) fn clear_boundary_cache(info_hash: [u8; 20]) {
    let dir = boundary_cache(info_hash);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "piece")
                && path.file_stem().and_then(|name| name.to_str())
                    .is_some_and(|name| name.parse::<u32>().is_ok())
            {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = std::fs::remove_dir(dir);
    }
}

pub(super) fn change_file_priorities(
    h: &mut TorrentHandle,
    store: &Store,
    files: &[usize],
    priority: FilePriority,
) -> Result<(), String> {
    if h.checking() {
        return Err("Wait for the current disk operation to finish.".into());
    }
    // Record what the disk worker finished first, so a piece the change
    // invalidates is not recorded as held after it.
    h.session.engine.settle_disk(underpass_engine::DISK_SETTLE);
    record_durable(h, store);
    let geometry = h.store.geometry();
    let mut priorities = h.store.priorities().to_vec();
    priorities.resize(h.files.len(), FilePriority::Normal);
    let piece_length = u64::from(geometry.piece_length);
    let mut changed = Vec::new();
    let mut ranges = Vec::new();
    let mut create_empty = false;
    for &file in files {
        let spec = geometry.files().get(file).ok_or("The file is no longer available.")?;
        let slot = priorities.get_mut(file).ok_or("The file is no longer available.")?;
        if *slot == priority {
            continue;
        }
        if !slot.wanted() && priority.wanted() && spec.length > 0 {
            ranges.push((spec.offset / piece_length) as usize..spec.end().div_ceil(piece_length) as usize);
        }
        create_empty |= spec.length == 0 && priority.wanted();
        *slot = priority;
        changed.push(file);
    }
    if changed.is_empty() {
        return Ok(());
    }
    ranges.sort_unstable_by_key(|range| range.start);
    let mut invalidate: Vec<std::ops::Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = invalidate.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            invalidate.push(range);
        }
    }
    let piece_store = PieceStore::new(PathBuf::from(&h.download_dir), geometry.clone())
        .map_err(|e| e.to_string())?
        .with_priorities(priorities.into(), boundary_cache(h.info_hash));
    if create_empty {
        piece_store.create_selected_empty_files().map_err(|e| e.to_string())?;
    }
    store.set_file_priorities(h.id, &changed, priority, &invalidate).map_err(|e| e.to_string())?;
    h.store.close_all();
    install_piece_store(h, Arc::new(piece_store), &invalidate);
    h.done = h.session.engine.is_complete();
    h.completed_unannounced &= h.session.engine.is_full_complete();
    h.reason = None;
    let _ = store.set_state(h.id, h.state(), None);
    Ok(())
}

/// Where a torrent's data goes (FR-5).
///
/// The add flow asks, so the chosen folder wins; an add that names none gets
/// the default folder from the caller, and without one the Downloads folder.
/// The folder the `.torrent` sits in is never used: torrent files are often
/// kept beside other work.
pub(super) fn resolve_download_dir(chosen: Option<&str>) -> PathBuf {
    PathBuf::from(chosen_or_downloads(chosen))
}

/// The folder an add named, else the user's Downloads folder (FR-5). The
/// default folder, when one is set, has already been put in `chosen`.
pub(super) fn chosen_or_downloads(chosen: Option<&str>) -> String {
    chosen
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map_or_else(underpass_disk::default_download_dir, str::to_string)
}

/// The folder a plugin's rule picks for this torrent, if a rule is in force
/// and it has a folder for the torrent's content.
pub(super) fn suggested_dir(
    policy: Option<&dyn underpass_plugin::DirectoryPolicy>,
    torrent: &underpass_core::Torrent,
) -> Option<String> {
    let files: Vec<(String, u64)> = torrent
        .files
        .iter()
        .map(|f| (f.path.components().join("/"), f.length))
        .collect();
    policy?
        .directory(&underpass_plugin::NewTorrent {
            name: &torrent.name,
            files: &files,
        })
        .filter(|dir| Path::new(dir).is_absolute())
}

/// Add a `.torrent` from a path (FR-1, FR-5).
///
/// `policy` is the folder rule to apply, passed only when the add named no
/// folder; where it has no folder for the content, `chosen_dir` stands.
pub(super) fn add_torrent(
    path: String,
    chosen_dir: Option<String>,
    policy: Option<&dyn underpass_plugin::DirectoryPolicy>,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    config: &Arc<underpass_engine::Config>,
) -> Option<underpass_dht::NodeId> {
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            report_failure(format!("Could not read {path}: {e}"));
            return None;
        }
    };
    let dir = resolve_download_dir(chosen_dir.as_deref());
    add_torrent_bytes(&raw, &path, &dir.display().to_string(), policy, engines, store, config)
}

pub(super) fn add_torrent_bytes(
    raw: &[u8],
    source: &str,
    dir_str: &str,
    policy: Option<&dyn underpass_plugin::DirectoryPolicy>,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    config: &Arc<underpass_engine::Config>,
) -> Option<underpass_dht::NodeId> {
    let torrent = match underpass_core::parse_torrent(raw) {
        Ok(t) => t,
        Err(e) => {
            report_failure(format!("{source} is not a usable torrent file: {e}"));
            return None;
        }
    };
    if !torrent.compat.is_usable() {
        report_failure(format!(
            "{source} cannot be added: its v1 and v2 piece hashes disagree, so the data could not be verified."
        ));
        return None;
    }
    let routed = suggested_dir(policy, &torrent);
    let dir_str = routed.as_deref().unwrap_or(dir_str);

    log_torrent(
        Level::Debug,
        &torrent.name,
        format_args!("saving to {dir_str}"),
    );

    match add_parsed(&torrent, dir_str, engines, store, config) {
        Ok(id) => {
            log_torrent(
                Level::Debug,
                &torrent.name,
                format_args!("added as torrent {id}"),
            );
            // The info hash is the DHT key, so the caller can look up peers.
            Some(torrent.info_hash)
        }
        Err(e) => {
            log_torrent(
                Level::Error,
                &torrent.name,
                format_args!("could not add: {e}"),
            );
            report_failure(format!("Could not add \"{}\": {e}", torrent.name));
            None
        }
    }
}

/// Add a parsed magnet link (FR-2). Metadata resolution needs peers, so the
/// torrent starts in the `metadata` state.
///
/// `id` is the id of the placeholder row the caller put on screen; keeping it
/// means the row does not move or lose its selection when it becomes real.
///
/// `uri` is what gets saved so the magnet survives a restart; `saved_row` is
/// its row when it is being restored rather than added.
///
/// `auto_dir` says the add named no folder, so a plugin's folder rule may
/// replace `chosen_dir` once the metadata shows what the torrent holds.
#[allow(clippy::too_many_arguments)]
pub(super) fn add_magnet(
    magnet: underpass_core::torrent::Magnet,
    uri: &str,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    config: &Arc<underpass_engine::Config>,
    id: i64,
    chosen_dir: Option<String>,
    auto_dir: bool,
    saved_row: Option<i64>,
    preview: Option<underpass_model::command::TorrentPreview>,
) {
    // The same magnet twice would be two rows for one torrent (FR-25).
    if engines.iter().any(|h| {
        magnet.info_hash == Some(h.info_hash)
            || magnet
                .info_hash_v2
                .is_some_and(|hash| h.info_hash_v2 == Some(hash))
    }) {
        underpass_log::warn!("that magnet is already in the list");
        if let Some(preview) = preview {
            preview.finish(Err("That magnet link is already in the list.".into()));
            return;
        }
        match saved_row {
            Some(row) => {
                let _ = store.remove_magnet(row);
            }
            None => report_failure("That magnet link is already in the list.".into()),
        }
        return;
    }
    let name = magnet
        .display_name
        .clone()
        .unwrap_or_else(|| "magnet torrent".to_string());

    // A magnet has no file list yet, so it is recorded with an empty geometry
    // and rebuilt once metadata arrives. Its folder is the one the user chose,
    // or the Downloads folder (FR-5).
    let dir = if preview.is_some() {
        ".".to_string()
    } else {
        chosen_or_downloads(chosen_dir.as_deref())
    };
    if preview.is_some() {
        log_torrent(Level::Debug, &name, format_args!("fetching magnet metadata for review"));
    } else {
        log_torrent(
            Level::Debug,
            &name,
            format_args!("magnet added (metadata pending), saving to {dir}"),
        );
    }
    let geometry = Geometry::new(
        16 * 1024,
        0,
        vec![FileSpec {
            relative: PathBuf::from(&name),
            length: 0,
            offset: 0,
        }],
    );
    let piece_store = match PieceStore::new(PathBuf::from(&dir), geometry.clone()) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            if let Some(preview) = preview {
                preview.finish(Err(format!("Could not prepare the metadata session. {e}")));
            } else if saved_row.is_none() {
                report_failure(format!("Could not use the folder {dir}: {e}"));
            } else {
                underpass_log::error!("cannot prepare the data directory: {e}");
            }
            return;
        }
    };
    // The magnet's hash identifies it to peers and to the listening socket,
    // which routes an inbound peer to the torrent it named (FR-23).
    let info_hash = magnet.info_hash.unwrap_or([0u8; 20]);
    let engine = TorrentEngine::new(
        piece_store.clone(),
        &geometry,
        info_hash,
        vec![],
        client_id(),
    );
    let session = new_session(engine, config);
    let mut handle = TorrentHandle {
        id,
        priority: TorrentPriority::Normal,
        info_hash,
        info_hash_v2: magnet.info_hash_v2,
        // A magnet has nothing to serve until its metadata arrives.
        info_dict: None,
        info_size: None,
        is_private: false,
        // A magnet's `.torrent` is fetched piece by piece from peers (FR-21).
        // Its magnet row is filled in below.
        stage: match preview {
            Some(preview) => Stage::Preview {
                layers: None,
                preview,
                exchange: underpass_engine::MetadataExchange::new(),
            },
            None => Stage::Magnet {
                layers: None,
                exchange: underpass_engine::MetadataExchange::new(),
                row: None,
            },
        },
        run: Run::Running,
        // Filled in below when the magnet carries an info hash and trackers.
        announcer: None,
        tracker_batch: Vec::new(),
        trackers: Vec::new(),
        name: name.clone(),
        session,
        store: piece_store,
        reason: Some("waiting for metadata".to_string()),
        download_dir: dir,
        total_length: 0,
        piece_count: 0,
        unrecorded: Vec::new(),
        done: false,
        seeding: Default::default(),
        seeded: 0.0,
        announced_once: false,
        completed_unannounced: false,
        auto_dir,
        key: next_handle_key(),
        files: Vec::new().into(),
        file_sizes: Vec::new().into(),
        file_dirs: vec![],
        view: Default::default(),
    };
    if magnet.info_hash.is_some() {
        handle.trackers = magnet
            .trackers
            .iter()
            .cloned()
            .map(|url| (url, 0))
            .collect();
    }
    for peer in magnet.peers.iter().filter_map(|peer| peer.parse().ok()) {
        handle.session.add_known_peer(peer);
    }
    // A magnet has no `.torrent` to store yet, so its link is saved instead
    // and it is re-added from that on the next start (FR-2, FR-28). It used
    // to live only in memory, so a restart lost it.
    if let Stage::Magnet { row, .. } = &mut handle.stage {
        *row = match saved_row {
            Some(row) => {
                if let Ok(Some(edited)) = store.magnet_trackers(row) {
                    handle.trackers = underpass_core::trackers::parse(&edited);
                }
                Some(row)
            }
            None => match store.add_magnet(uri, &handle.download_dir, auto_dir) {
                Ok(row) => Some(row),
                Err(e) => {
                    underpass_log::warn!("could not save the magnet: {e}");
                    None
                }
            },
        };
    }
    engines.push(handle);
}

/// Register a parsed torrent with the store and build its engine.
pub(super) fn add_parsed(
    torrent: &underpass_core::Torrent,
    download_dir: &str,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    config: &Arc<underpass_engine::Config>,
) -> Result<i64, String> {
    add_parsed_with_start(
        torrent, download_dir, engines, store, config, true, Vec::new(), TorrentPriority::Normal,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn add_parsed_with_start(
    torrent: &underpass_core::Torrent,
    download_dir: &str,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    config: &Arc<underpass_engine::Config>,
    start: bool,
    priorities: Vec<FilePriority>,
    priority: TorrentPriority,
) -> Result<i64, String> {
    // A duplicate is refused rather than silently adding a second copy (FR-25).
    if let Some(existing) = store
        .find_by_info_hash(&torrent.info_hash)
        .map_err(|e| format!("lookup failed: {e}"))?
    {
        return Err(format!("already added as torrent {existing}"));
    }

    let priorities: Arc<[FilePriority]> = priorities.into();
    let geometry = geometry_of(torrent);
    let piece_store = Arc::new(
        PieceStore::new(PathBuf::from(download_dir), geometry.clone())
            .map_err(|e| format!("cannot open the data directory: {e}"))?
            .with_priorities(priorities.clone(), boundary_cache(torrent.info_hash)),
    );
    piece_store.create_selected_empty_files().map_err(|e| e.to_string())?;
    let engine = TorrentEngine::new(
        piece_store.clone(),
        &geometry,
        torrent.info_hash,
        torrent.v1_piece_hashes.clone(),
        client_id(),
    )
    .with_v2_hashes(torrent.v2_piece_hashes.clone());
    let present = vec![false; torrent.piece_count as usize];
    // The session owns the engine and drives its connections (FR-15, FR-26).
    // Listening is not per torrent: the process binds one socket and routes
    // each inbound peer by the info hash it names (FR-23).
    let mut session = new_session(engine, config);
    session.engine.seed_have(&present);

    let mut files = Vec::new();
    let mut file_dirs = Vec::new();
    for f in &torrent.files {
        let rel = f.path.components().join("/");
        files.push(rel.clone());
        if let Some((dir, _)) = rel.rsplit_once('/') {
            file_dirs.push(dir.to_string());
        }
    }
    // The list is shared with the window for the delete confirmation (FR-49).
    let files: Arc<[String]> = files.into();
    // BEP 9 serves the information dictionary, which a torrent read from a
    // file already carries inside its raw bytes. Only its size is kept here;
    // the bytes are read from the store if a peer ever asks for them.
    let info_size = torrent
        .metadata
        .as_deref()
        .and_then(underpass_wire::metadata::info_dict_range)
        .map(|range| range.len() as u32);
    session.set_metadata_size(info_size);
    let done = session.engine.is_complete();
    let state = if start { active_state(&session.engine) } else { TorrentState::Paused };
    let id = store
        .add_torrent_with_priorities(torrent, download_dir, &priorities, state, priority)
        .map_err(|e| format!("could not record the torrent: {e}"))?;
    let _ = store.set_clean_shutdown(false);

    engines.push(TorrentHandle {
        id,
        priority,
        info_hash: torrent.info_hash,
        info_hash_v2: torrent.info_hash_v2,
        info_dict: None,
        info_size,
        is_private: torrent.is_private,
        // A file's metadata is known already, so no exchange is needed.
        stage: Stage::Ready,
        run: if start { Run::Running } else { Run::Paused },
        // A torrent read from a file announces to the trackers it lists.
        announcer: None,
        tracker_batch: Vec::new(),
        trackers: tracker_urls(torrent),
        name: torrent.name.clone(),
        session,
        store: piece_store,
        reason: None,
        download_dir: download_dir.to_string(),
        total_length: torrent.total_length,
        piece_count: torrent.piece_count,
        // Sizes are read here so the multi-file view has them from the start,
        // rather than waiting for the first metadata refresh (FR-53).
        file_sizes: torrent
            .files
            .iter()
            .map(|f| f.length)
            .collect::<Vec<u64>>()
            .into(),
        unrecorded: Vec::new(),
        done,
        seeding: Default::default(),
        seeded: 0.0,
        announced_once: false,
        completed_unannounced: false,
        auto_dir: false,
        key: next_handle_key(),
        files,
        file_dirs,
        view: Default::default(),
    });
    if let Some(h) = engines.last() {
        warn_if_short_of_space(h);
    }
    Ok(id)
}
