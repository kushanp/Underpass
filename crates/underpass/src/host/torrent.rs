use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use underpass_core::{SeedDefaults, SeedLimits, TorrentPriority, TorrentState};
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::TorrentEngine;
use underpass_log::Level;
use underpass_model::{TorrentRow, UiState};
use underpass_store::Store;
use super::{client_id, log_torrent, new_session, next_handle_key, release_idle_torrent, report_failure, sync_trackers, tracker_urls, warn_if_short_of_space};
use super::inbox::wake_engine;
use super::run_loop::absorb_durable;
use super::storage::{boundary_cache, rebuild_session, suggested_dir};

/// One torrent's engine and the state the loop needs.
pub(super) struct TorrentHandle {
    pub(super) id: i64,
    pub(super) priority: TorrentPriority,
    /// The torrent's v1 info hash, which is also the DHT key (FR-17).
    pub(super) info_hash: underpass_dht::NodeId,
    /// The magnet's v2 info hash, when it carried one, so metadata that
    /// arrives for a v2-only torrent can still be checked (FR-21, BEP 52).
    pub(super) info_hash_v2: Option<[u8; 20]>,
    /// The information dictionary, read from the store the first time a peer
    /// asks for it, which is what BEP 9 serves (FR-21).
    pub(super) info_dict: Option<Arc<[u8]>>,
    /// Its size, which is known as soon as the torrent is and is what the
    /// extension handshake advertises (BEP 9).
    pub(super) info_size: Option<u32>,
    /// True when the torrent is private, in which case its metadata is not
    /// offered to peers (BEP 27).
    pub(super) is_private: bool,
    /// Where the torrent is in its life: a preview, a magnet, being checked,
    /// or ready.
    pub(super) stage: Stage,
    /// Whether it runs, and if not, why not.
    pub(super) run: Run,
    /// Announces this torrent to its trackers on a schedule (FR-20, NFR-20).
    pub(super) announcer: Option<Box<dyn underpass_plugin::TrackerSource>>,
    /// The last schedule while the announcer is on the network pool.
    pub(super) tracker_batch: Vec<underpass_plugin::TrackerStatus>,
    pub(super) trackers: Vec<(String, usize)>,
    pub(super) name: String,
    /// The live connections and the download engine for this torrent. The
    /// session owns the engine, so the two are one object (FR-15, FR-26).
    pub(super) session: underpass_engine::Session,
    pub(super) store: Arc<PieceStore>,
    /// Why the torrent is in its state, or what it is doing: an error, a
    /// move, a magnet waiting for its metadata.
    pub(super) reason: Option<String>,
    pub(super) download_dir: String,
    pub(super) total_length: u64,
    pub(super) piece_count: u32,
    /// Durable pieces not yet written to the database; recorded in one
    /// transaction on the next loop pass.
    pub(super) unrecorded: Vec<u32>,
    /// Set once the torrent's completion is recorded: every wanted piece is
    /// verified. It marks the event (the completed announce, the plugins'
    /// `Completed`), which the derived state cannot.
    pub(super) done: bool,
    /// When it stops seeding (FR-10).
    pub(super) seeding: SeedLimits,
    /// Seconds spent seeding, across runs.
    pub(super) seeded: f64,
    /// True after the first successful announce, so later ones omit `started`.
    pub(super) announced_once: bool,
    /// Set when the download finishes, until a `completed` announce carries it.
    pub(super) completed_unannounced: bool,
    /// A magnet whose add named no folder: `download_dir` is a fallback that
    /// a plugin's folder rule may replace when the metadata shows the content.
    pub(super) auto_dir: bool,
    /// A process-unique key, stable for the handle's life. A magnet's `id`
    /// changes when its metadata lands, so work that comes back later (an
    /// announce) finds its torrent by this instead.
    pub(super) key: u64,
    /// File paths relative to the download directory, for a data delete and
    /// for the confirmation that names them (FR-49). Shared with the view
    /// model rather than copied per snapshot, so publishing stays cheap.
    pub(super) files: Arc<[String]>,
    /// Each file's size in bytes, parallel to `files`, for the multi-file view
    /// (FR-53).
    pub(super) file_sizes: Arc<[u64]>,
    /// Directories those files live in, so they can be tidied up.
    pub(super) file_dirs: Vec<String>,
    /// The piece map and per-file progress last shown, rebuilt only when
    /// the held pieces change.
    pub(super) view: std::cell::RefCell<Option<PieceView>>,
}

/// The parts of a torrent's row that follow its held pieces.
///
/// They were rebuilt for every torrent on every publish, four times a
/// second: a copy of the whole piece map and a pass over every file's
/// pieces, for a paused torrent as much as an active one (NFR-2, NFR-14).
pub(super) struct PieceView {
    pub(super) revision: u64,
    pub(super) piece_states: Arc<[bool]>,
    pub(super) file_progress: Arc<[u32]>,
}

/// Where a torrent is in its life (A9).
///
/// It replaces four fields (`metadata`, `magnet_row`, `preview`, `checking`)
/// that had to agree with each other and with a stored state.
pub(super) enum Stage {
    /// Fetched for the add dialog only: never saved and not in the list. The
    /// exchange resolves its metadata (BEP 9), which the dialog then shows.
    Preview {
        preview: underpass_model::command::TorrentPreview,
        exchange: underpass_engine::MetadataExchange,
        layers: Option<Box<PendingLayers>>,
    },
    /// A magnet waiting for its information dictionary (FR-2, FR-21). `row`
    /// is its saved magnet row, which becomes a torrent row with the
    /// metadata (FR-28); `None` only when saving it failed.
    Magnet {
        exchange: underpass_engine::MetadataExchange,
        row: Option<i64>,
        layers: Option<Box<PendingLayers>>,
    },
    /// Its data is being re-verified or moved on the check thread (FR-7,
    /// FR-8). Nothing transfers meanwhile; `run` holds what follows, so a
    /// start or pause during the check only changes that.
    Checking,
    /// A torrent with its metadata, saved as a torrent row.
    Ready,
}

/// A v2 magnet's metadata, in, and the piece layers it still needs from
/// peers before it can become a torrent (BEP 52).
pub(super) struct PendingLayers {
    /// The info dictionary as a one-key torrent.
    wrapped: Vec<u8>,
    exchange: underpass_engine::LayerExchange,
}

/// Whether a torrent runs, and if not, why not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Run {
    Running,
    /// Paused by the user, or added paused.
    Paused,
    /// Stopped at its seeding ratio limit (FR-10).
    Stopped,
    /// Stopped by an error; `reason` says which.
    Failed,
}

/// A finished re-verify or move, sent back from the check thread.
pub(super) struct CheckDone {
    pub(super) key: u64,
    pub(super) outcome: Outcome,
}

/// What a check-thread job produced.
pub(super) enum Outcome {
    /// A re-verify: the pieces that failed their hash, or why the data could
    /// not be read.
    Verified(Result<Vec<u32>, String>),
    /// A move to `to`, or why it was undone.
    Moved {
        to: PathBuf,
        result: Result<(), String>,
    },
}

/// One disk-heavy job at a time: two at once only fight over the disk.
pub(super) fn disk_turn() -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// The channel finished checks come back on, shared by every caller.
pub(super) fn check_channel() -> &'static (
    mpsc::Sender<CheckDone>,
    std::sync::Mutex<mpsc::Receiver<CheckDone>>,
) {
    static CHANNEL: std::sync::OnceLock<(
        mpsc::Sender<CheckDone>,
        std::sync::Mutex<mpsc::Receiver<CheckDone>>,
    )> = std::sync::OnceLock::new();
    CHANNEL.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        (tx, std::sync::Mutex::new(rx))
    })
}

/// Re-hash a torrent's pieces on a thread of their own (FR-7, NFR-22).
///
/// Hashing a large torrent reads all of it, which took minutes on the engine
/// thread, freezing every other torrent and the window with it. The torrent
/// is paused and shown as checking meanwhile, so nothing writes the data
/// under the check, and the result is applied by [`collect_checks`].
/// Checks run one at a time, since two at once only fight over the disk.
pub(super) fn start_check(h: &mut TorrentHandle) {
    if h.checking() {
        return;
    }
    h.stage = Stage::Checking;
    // A torrent stopped by an error or its ratio is paused once checked,
    // as one paused by the user is.
    if h.run != Run::Running {
        h.run = Run::Paused;
    }
    h.session.close_all();
    absorb_durable(h);
    h.reason = None;
    let key = h.key;
    let store = h.store.clone();
    let present = h.session.engine.stored().to_vec();
    let hashes = h.session.engine.hashes().clone();
    let done = check_channel().0.clone();
    let spawned = std::thread::Builder::new()
        .name("underpass-check".into())
        .spawn(move || {
            let _turn = disk_turn();
            let result = underpass_disk::reverify(&store, &present, &hashes).map_err(|e| e.to_string());
            store.close_all();
            let _ = done.send(CheckDone {
                key,
                outcome: Outcome::Verified(result),
            });
            wake_engine();
        });
    if let Err(e) = spawned {
        let _ = check_channel().0.send(CheckDone {
            key,
            outcome: Outcome::Verified(Err(format!("cannot start the check: {e}"))),
        });
    }
}

/// Apply every finished check to its torrent.
pub(super) fn collect_checks(engines: &mut [TorrentHandle], store: &Store) {
    let finished: Vec<CheckDone> = match check_channel().1.lock() {
        Ok(rx) => rx.try_iter().collect(),
        Err(_) => return,
    };
    for done in finished {
        // A torrent removed while it was checked is simply gone. One removed
        // while it moved leaves its data wherever the move left it.
        let Some(h) = engines.iter_mut().find(|h| h.key == done.key) else {
            if let Outcome::Moved { to, result } = &done.outcome {
                underpass_log::info!(
                    "a removed torrent's move to {} ended: {}",
                    to.display(),
                    result.as_ref().err().map_or("done", String::as_str)
                );
            }
            continue;
        };
        if !h.checking() {
            continue;
        }
        h.stage = Stage::Ready;
        let result = match done.outcome {
            Outcome::Verified(result) => result,
            Outcome::Moved { to, result } => {
                finish_move(h, to, result, store);
                continue;
            }
        };
        match result {
            Ok(bad) => {
                let mut present = h.session.engine.stored().to_vec();
                for p in &bad {
                    if let Some(slot) = present.get_mut(*p as usize) {
                        *slot = false;
                    }
                }
                h.session.engine.set_have_exact(&present);
                h.done = h.session.engine.is_complete();
                h.reason = None;
                let _ = store.set_piece_presence(h.id, &present);
                let _ = store.set_state(h.id, h.state(), None);
                let _ = store.set_torrent_clean(h.id, false);
                log_torrent(
                    Level::Info,
                    &h.name,
                    format_args!(
                        "check finished: {} bad piece(s), {} held",
                        bad.len(),
                        h.completed_pieces()
                    ),
                );
                underpass_log::info!("torrent {}: {} bad piece(s)", h.id, bad.len());
            }
            Err(e) => {
                h.run = Run::Failed;
                h.reason = Some(format!("verify failed: {e}"));
                let _ = store.set_state(h.id, h.state(), h.reason.as_deref());
                underpass_log::error!("torrent {} verify failed: {e}", h.id);
            }
        }
    }
}

/// Carry on from a finished move: from the new folder when it worked, from
/// the old one, with the reason shown, when it did not (FR-8, FR-50).
pub(super) fn finish_move(
    h: &mut TorrentHandle,
    to: PathBuf,
    result: Result<(), String>,
    store: &Store,
) {
    let outcome = result.and_then(|()| rebuild_session(h, to.clone()));
    h.done = h.session.engine.is_complete();
    match outcome {
        Ok(()) => {
            h.download_dir = to.display().to_string();
            let _ = store.set_download_dir(h.id, &h.download_dir);
            h.reason = None;
            log_torrent(
                Level::Info,
                &h.name,
                format_args!("moved to {}", h.download_dir),
            );
        }
        Err(e) => {
            if data_unavailable(&e) {
                report_failure(format!(
                    "Could not move \"{}\" to {}: {e}\n\nThe torrent is stopped. Restore the files and start it again, or verify it so the missing pieces can be downloaded.",
                    h.name,
                    to.display()
                ));
                note_disk_failure(h, store, e);
                return;
            }
            // The data is where it was and the torrent carries on there.
            h.reason = Some(format!("move failed: {e}"));
            log_torrent(Level::Error, &h.name, format_args!("move failed: {e}"));
            report_failure(format!(
                "Could not move \"{}\" to {}: {e}\n\nThe data is still in {}.",
                h.name,
                to.display(),
                h.download_dir
            ));
        }
    }
    let _ = store.set_state(h.id, h.state(), None);
}

/// True when `reason` means the torrent's own files are gone or unreadable.
///
/// Matched on the start of the disk error so a copy that failed for some
/// other reason, whose text merely mentions an i/o error later, still resumes
/// from the old folder.
pub(super) fn data_unavailable(reason: &str) -> bool {
    reason.starts_with("file is missing")
        || reason.starts_with("download folder is missing")
        || reason.starts_with("file was truncated")
        || reason.starts_with("i/o error on")
}

/// Every file that already holds verified bytes is present and long enough.
///
/// A magnet, or a torrent still fetching its metadata, has nothing to check.
/// A file that has never held a verified piece is not required (FR-4).
pub(super) fn stored_data_ready(h: &mut TorrentHandle) -> Result<(), String> {
    if !h.persisted() {
        return Ok(());
    }
    h.session.engine.probe_all_stored_data()
}

/// Stop `h` because its files disappeared or the disk rejected a write.
///
/// The row shows the reason. Peers are dropped when the torrent was running,
/// so it neither uploads zeros nor keeps asking for blocks. Other torrents
/// are left running. The same reason reported twice does not announce a
/// second stop.
pub(super) fn note_disk_failure(h: &mut TorrentHandle, store: &Store, reason: String) {
    if h.state() == TorrentState::Error && h.reason.as_deref() == Some(reason.as_str()) {
        return;
    }
    log_torrent(Level::Error, &h.name, format_args!("{reason}"));
    let was_running = !h.paused();
    h.run = Run::Failed;
    h.reason = Some(reason);
    if was_running {
        release_idle_torrent(h);
    } else {
        h.session.close_all();
        h.store.close_all();
    }
    if h.persisted() {
        let _ = store.set_state(h.id, h.state(), h.reason.as_deref());
    }
}

impl TorrentHandle {
    /// The state shown and saved, derived from the stage, the run state and
    /// the engine, so it cannot disagree with them.
    pub(super) fn state(&self) -> TorrentState {
        match (&self.stage, self.run) {
            (Stage::Checking, _) => TorrentState::Checking,
            (_, Run::Failed) => TorrentState::Error,
            (_, Run::Stopped) => TorrentState::Stopped,
            (_, Run::Paused) => TorrentState::Paused,
            (Stage::Preview { .. } | Stage::Magnet { .. }, Run::Running) => TorrentState::Metadata,
            (Stage::Ready, Run::Running) => active_state(&self.session.engine),
        }
    }
    /// Not transferring: paused, stopped, failed, or being checked.
    pub(super) fn paused(&self) -> bool {
        self.run != Run::Running || matches!(self.stage, Stage::Checking)
    }
    /// A hybrid's v2 swarm hash: its truncated SHA-256, when that is not the
    /// hash it is already known by (BEP 52). None for v1 and v2-only.
    pub(super) fn v2_swarm(&self) -> Option<[u8; 20]> {
        self.info_hash_v2.filter(|v2| *v2 != self.info_hash && *v2 != [0; 20])
    }
    /// Every swarm the torrent is in: its own and, for a hybrid, its v2 one.
    pub(super) fn swarms(&self) -> Vec<[u8; 20]> {
        std::iter::once(self.info_hash).chain(self.v2_swarm()).collect()
    }
    /// The add dialog's preview, for a handle fetched only for it.
    pub(super) fn preview(&self) -> Option<&underpass_model::command::TorrentPreview> {
        match &self.stage {
            Stage::Preview { preview, .. } => Some(preview),
            _ => None,
        }
    }
    pub(super) fn is_preview(&self) -> bool {
        matches!(self.stage, Stage::Preview { .. })
    }
    /// The saved magnet row of a magnet still waiting for its metadata.
    pub(super) fn magnet_row(&self) -> Option<i64> {
        match self.stage {
            Stage::Magnet { row, .. } => row,
            _ => None,
        }
    }
    /// Saved as a torrent row: it has metadata, and is not a preview.
    pub(super) fn persisted(&self) -> bool {
        matches!(self.stage, Stage::Ready | Stage::Checking)
    }
    pub(super) fn checking(&self) -> bool {
        matches!(self.stage, Stage::Checking)
    }
    /// Rebuild an engine from a stored torrent, re-verifying if the previous
    /// session ended uncleanly (FR-31, NFR-22).
    pub(super) fn restore(
        store: &Store,
        t: &underpass_store::StoredTorrent,
        base: &Path,
        config: &Arc<underpass_engine::Config>,
    ) -> Result<Self, String> {
        let torrent = t
            .to_torrent()
            .map_err(|e| format!("metadata unusable: {e}"))?;

        // The download directory is stored absolute when the user chose one.
        let root = PathBuf::from(&t.download_dir);
        let root = if root.is_absolute() {
            root
        } else {
            base.join(&t.download_dir)
        };
        let geometry = geometry_of(&torrent);
        let priorities = store.file_priorities(t.id, torrent.files.len())
            .map_err(|e| format!("cannot read file priorities: {e}"))?;
        let piece_store = Arc::new(
            PieceStore::new(root.clone(), geometry.clone())
                .map_err(|e| format!("cannot open the data directory: {e}"))?
                .with_priorities(priorities.into(), boundary_cache(t.info_hash)),
        );
        let engine = TorrentEngine::new(
            piece_store.clone(),
            &geometry,
            t.info_hash,
            t.v1_piece_hashes.clone(),
            client_id(),
        )
        .with_v2_hashes(torrent.v2_piece_hashes.clone());
        let mut present = store
            .piece_presence(t.id)
            .map_err(|e| format!("cannot read the piece state: {e}"))?;
        // Keep the bitmap the same length as the piece count.
        present.resize(torrent.piece_count as usize, false);

        let mut session = new_session(engine, config);
        session.engine.seed_have(&present);
        session.set_limits(t.dl_limit, t.ul_limit);
        let done = session.engine.is_complete();

        let mut files = Vec::new();
        let mut file_dirs = Vec::new();
        for f in &torrent.files {
            let rel = f.path.components().join("/");
            files.push(rel.clone());
            if let Some((dir, _)) = rel.rsplit_once('/') {
                file_dirs.push(dir.to_string());
            }
        }
        let files: Arc<[String]> = files.into();

        Ok(Self {
            id: t.id,
            priority: t.priority,
            info_hash: t.info_hash,
            info_hash_v2: t.info_hash_v2,
            // A restored torrent can serve its metadata from the store, which
            // is read on demand (FR-21).
            info_dict: None,
            info_size: torrent
                .metadata
                .as_deref()
                .and_then(underpass_wire::metadata::info_dict_range)
                .map(|range| range.len() as u32),
            is_private: t.is_private,
            // Read from the restored torrent so the file list has sizes
            // immediately, without waiting for the first metadata refresh
            // (FR-53).
            file_sizes: torrent
                .files
                .iter()
                .map(|f| f.length)
                .collect::<Vec<u64>>()
                .into(),
            stage: Stage::Ready,
            // A torrent that was mid-download resumes; a paused one stays
            // paused. One stopped by an error or its ratio runs again.
            run: if t.state == TorrentState::Paused { Run::Paused } else { Run::Running },
            announcer: None,
            tracker_batch: Vec::new(),
            trackers: t.trackers.as_deref()
                .map_or_else(|| tracker_urls(&torrent), underpass_core::trackers::parse),
            name: t.name.clone(),
            session,
            store: piece_store,
            reason: t.reason.clone(),
            download_dir: root.display().to_string(),
            total_length: torrent.total_length,
            piece_count: torrent.piece_count,
            unrecorded: Vec::new(),
            done,
            seeding: SeedLimits::from_stored(t.ratio_limit, t.seeding_time_limit),
            seeded: t.seeded_secs as f64,
            announced_once: false,
            completed_unannounced: false,
            auto_dir: false,
            key: next_handle_key(),
            files,
            file_dirs,
            view: Default::default(),
        })
    }

    pub(super) fn completed_pieces(&self) -> u32 {
        self.session.engine.completed_pieces()
    }

    /// The row this torrent contributes to the view model (FR-37).
    /// The piece map and per-file progress, from the cache while the held
    /// pieces are unchanged.
    pub(super) fn piece_view(&self) -> (Arc<[bool]>, Arc<[u32]>) {
        let engine = &self.session.engine;
        let revision = engine.have_revision();
        let mut cached = self.view.borrow_mut();
        let fresh = cached.as_ref().is_some_and(|v| v.revision == revision);
        if !fresh {
            *cached = Some(PieceView {
                revision,
                piece_states: Arc::from(engine.piece_states()),
                file_progress: engine
                    .file_progress()
                    .iter()
                    .map(|f| f.percent())
                    .collect::<Vec<u32>>()
                    .into(),
            });
        }
        let v = cached.as_ref().expect("just filled");
        (v.piece_states.clone(), v.file_progress.clone())
    }

    pub(super) fn to_row(&self, rates: (u64, u64)) -> TorrentRow {
        let progress = self.session.engine.progress();
        let active = self.session.engine.active_pieces();
        let (piece_states, file_progress) = self.piece_view();
        TorrentRow {
            id: self.id,
            priority: self.priority,
            name: self.name.clone(),
            state: ui_state(self.state()),
            fraction: progress.fraction,
            downloaded: progress.downloaded,
            uploaded: progress.uploaded,
            download_rate: rates.0,
            upload_rate: rates.1,
            connected_peers: progress.connected_peers,
            known_peers: progress.known_peers,
            banned_peers: self.session.engine.counters().peers_banned,
            trackers: self.tracker_rows(),
            peers: self.session.connected_peers().into_iter().map(|peer| underpass_model::view::PeerRow {
                address: peer.address.to_owned(),
                transport: peer.transport,
                download_rate: peer.download_rate,
                upload_rate: peer.upload_rate,
            }).collect(),
            reason: self.reason.clone(),
            total_length: self.total_length,
            piece_count: self.piece_count,
            completed_pieces: progress.completed_pieces,
            download_dir: self.download_dir.clone(),
            // Shared, not copied: the window only reads it for a delete
            // confirmation (FR-49), and the snapshot is republished at 4 Hz.
            files: self.files.clone(),
            // Per-file progress is derived from piece state, and rebuilt only
            // when the held pieces change (FR-53, FR-43).
            file_sizes: self.file_sizes.clone(),
            file_progress,
            file_priorities: self.store.priorities().clone(),
            seeding: self.seeding,
            download_limit: self.session.limits().0,
            upload_limit: self.session.limits().1,
            unreconcilable: self.session.engine.is_unreconcilable(),
            // The piece map is copied only when it changes, and shared with
            // every frame until then (FR-43). `active_pieces` is read once
            // because the detail row pairs each active piece with its block
            // counts, and the two must line up.
            piece_states,
            active_pieces: Arc::from(active.as_slice()),
            active_progress: Arc::from(
                active
                    .iter()
                    .map(|p| self.session.engine.piece_block_progress(*p))
                    .collect::<Vec<_>>()
                    .as_slice(),
            ),
        }
    }

    fn tracker_rows(&self) -> Arc<[underpass_model::view::TrackerRow]> {
        use underpass_model::view::TrackerRow;

        if !self.paused() {
            if let Some(announcer) = &self.announcer {
                let statuses = announcer.tracker_statuses();
                if !statuses.is_empty() {
                    return statuses.into_iter().map(|tracker| TrackerRow {
                        url: tracker.url,
                        tier: tracker.tier,
                        status: tracker.status,
                        next_announce_in: Some(tracker.next_announce_in),
                    }).collect();
                }
            } else if !self.tracker_batch.is_empty() {
                return self.tracker_batch.iter().map(|tracker| TrackerRow {
                    url: tracker.url.clone(),
                    tier: tracker.tier,
                    status: if tracker.next_announce_in == 0 { "Announce pending" } else { tracker.status },
                    next_announce_in: Some(tracker.next_announce_in).filter(|&seconds| seconds > 0),
                }).collect();
            }
        }

        let status = if self.paused() { "Paused" } else { "Inactive" };
        let mut seen = std::collections::HashSet::new();
        self.trackers.iter().filter(|(url, _)| !url.is_empty() && seen.insert(url.as_str()))
            .map(|(url, tier)| TrackerRow {
                url: url.clone(),
                tier: *tier,
                status,
                next_announce_in: None,
            }).collect()
    }
}

/// Map the engine's state to the UI's (FR-13).
pub(super) fn active_state(engine: &TorrentEngine) -> TorrentState {
    if engine.is_full_complete() {
        TorrentState::Seeding
    } else if engine.is_complete() {
        TorrentState::Done
    } else {
        TorrentState::Downloading
    }
}

pub(super) fn ui_state(s: TorrentState) -> UiState {
    match s {
        TorrentState::Metadata => UiState::Metadata,
        TorrentState::Checking => UiState::Checking,
        TorrentState::Downloading => UiState::Downloading,
        TorrentState::Seeding => UiState::Seeding,
        TorrentState::Paused => UiState::Paused,
        TorrentState::Queued => UiState::Queued,
        TorrentState::Error => UiState::Error,
        TorrentState::Stopped => UiState::Stopped,
        TorrentState::Done => UiState::Done,
    }
}

/// Build the piece geometry for a parsed torrent.
pub(super) fn geometry_of(t: &underpass_core::Torrent) -> Geometry {
    let files: Vec<FileSpec> = t
        .files
        .iter()
        .map(|f| FileSpec {
            relative: f.path.components().iter().collect(),
            length: f.length,
            offset: f.offset,
        })
        .collect();
    let geometry = Geometry::new(t.piece_length, t.total_length, files);
    // A v2-only torrent's pieces end with their files (BEP 52); a hybrid's
    // v1 pieces run on through the pad zeros, as v1 peers send them.
    if t.compat == underpass_core::Compat::V2 {
        geometry.aligned()
    } else {
        geometry
    }
}

/// Advance a v2 magnet's layer exchange: take the peers' answers, ask for
/// what is missing, and once every layer is in, return the torrent made
/// whole with them (BEP 52). A torrent that then fails to parse, or names
/// another swarm, is dropped and the layers fetched again.
fn fetch_layers(
    session: &mut underpass_engine::Session,
    pending: &mut PendingLayers,
    name: &str,
    wanted_v1: underpass_dht::NodeId,
    wanted_v2: Option<[u8; 20]>,
) -> Option<underpass_core::Torrent> {
    while let Some((peer, reply)) = session.engine.take_hash_reply() {
        match pending.exchange.on_reply(peer, &reply) {
            underpass_engine::LayerStep::FileFailed { peer } => {
                underpass_log::debug!("torrent {name}: peer {peer} did not give a piece layer");
            }
            underpass_engine::LayerStep::FileDone => {
                let (done, total) = pending.exchange.progress();
                log_torrent(Level::Info, name, format_args!("piece layers {done}/{total}"));
            }
            underpass_engine::LayerStep::Progress | underpass_engine::LayerStep::Ignored => {}
        }
    }
    let live = session.live_peers();
    pending.exchange.prune(&live);
    let v2_peers = session.engine.v2_peers();
    for (peer, span) in pending.exchange.requests(&v2_peers, std::time::Instant::now()) {
        session.send_message(peer, underpass_wire::Message::HashRequest(span));
    }
    if !pending.exchange.is_complete() {
        return None;
    }
    let whole = underpass_core::torrent::with_piece_layers(&pending.wrapped, &pending.exchange.layers())
        .and_then(|raw| underpass_core::parse_torrent(&raw));
    match whole {
        Ok(t) if metadata_matches(wanted_v1, wanted_v2, &t) => Some(t),
        other => {
            let why = other.err().map_or("it names another torrent".to_string(), |e| e.to_string());
            log_torrent(Level::Warn, name, format_args!("the fetched piece layers were refused: {why}"));
            let needed = underpass_core::torrent::needed_layers(&pending.wrapped);
            if let Ok((piece_length, needed)) = needed {
                pending.exchange = underpass_engine::LayerExchange::new(piece_length, needed);
            }
            None
        }
    }
}

/// Advance the metadata exchange for every magnet still waiting (FR-21).
///
/// A magnet's `.torrent` arrives from peers in 16 KiB pieces. This records
/// what has been asked for and, once every piece has arrived, rebuilds the
/// torrent's engine and marks it downloading. A torrent whose metadata never
/// completes stays in the `metadata` state with a reason, which is what the UI
/// shows (FR-13, FR-14).
pub(super) fn resolve_magnet_metadata(
    engines: &mut [TorrentHandle],
    store: &Store,
    policy: Option<&dyn underpass_plugin::DirectoryPolicy>,
) {
    for h in engines.iter_mut() {
        // Everything the peers sent since the last tick, drained once: some of
        // it answers our own requests, some of it asks us for metadata. A peer
        // asking is answered whether or not this torrent is still waiting for
        // its own (FR-21).
        let incoming: Vec<(u32, u8, Vec<u8>)> =
            std::iter::from_fn(|| h.session.engine.take_extension()).collect();
        for (peer, id, payload) in &incoming {
            if *id == underpass_wire::pex::UT_PEX_ID {
                if let Ok(message) = underpass_wire::pex::decode(payload) {
                    h.session.apply_pex(&message);
                }
                continue;
            }
            if *id != underpass_wire::metadata::UT_METADATA_ID {
                continue;
            }
            if let Ok(underpass_wire::metadata::Message::Request { piece, .. }) =
                underpass_wire::metadata::decode(payload)
            {
                let reply = metadata_reply(h, store, piece);
                h.session
                    .send_extension(*peer, underpass_wire::metadata::UT_METADATA_ID, reply);
            }
        }

        if h.state() != TorrentState::Metadata {
            continue;
        }
        // The hashes the magnet asked for, read before the exchange borrows the
        // handle: metadata for a different torrent must not be applied (FR-21).
        let wanted_v1 = h.info_hash;
        let wanted_v2 = h.info_hash_v2;
        let mut resolved: Option<underpass_core::Torrent> = None;
        let mut failed = false;
        {
            let (Stage::Preview { exchange, layers, .. } | Stage::Magnet { exchange, layers, .. }) = &mut h.stage
            else {
                continue;
            };
            for (peer, id, payload) in incoming {
                if id != underpass_wire::metadata::UT_METADATA_ID || resolved.is_some() || layers.is_some() {
                    continue;
                }
                match exchange.on_message(&payload) {
                    underpass_engine::MetadataStep::Complete(t) => {
                        if metadata_matches(wanted_v1, wanted_v2, &t) {
                            resolved = Some(*t);
                        } else {
                            log_torrent(
                                Level::Warn,
                                &h.name,
                                format_args!("a peer sent metadata for another torrent"),
                            );
                            exchange.peer_gone(peer);
                        }
                    }
                    underpass_engine::MetadataStep::NeedsLayers { wrapped, info_hash_v2, piece_length, needed } => {
                        // A v2 torrent's metadata: its identity is its v2
                        // hash, which a v2-only magnet also joins under.
                        if wanted_v2 == Some(info_hash_v2) || wanted_v1 == info_hash_v2 {
                            log_torrent(
                                Level::Info,
                                &h.name,
                                format_args!("metadata in; fetching {} piece layer(s)", needed.len()),
                            );
                            let exchange = underpass_engine::LayerExchange::new(piece_length, needed);
                            *layers = Some(Box::new(PendingLayers { wrapped, exchange }));
                        } else {
                            log_torrent(
                                Level::Warn,
                                &h.name,
                                format_args!("a peer sent metadata for another torrent"),
                            );
                            exchange.peer_gone(peer);
                        }
                    }
                    underpass_engine::MetadataStep::Progress { have, total } => {
                        underpass_log::info!("torrent {}: metadata {}/{} piece(s)", h.id, have, total);
                    }
                    underpass_engine::MetadataStep::Rejected { piece } => {
                        underpass_log::debug!("torrent {}: metadata piece {piece} refused", h.id);
                    }
                    underpass_engine::MetadataStep::Malformed => {
                        underpass_log::warn!("torrent {}: a peer sent malformed metadata", h.id);
                    }
                    underpass_engine::MetadataStep::Idle | underpass_engine::MetadataStep::Request { .. } => {}
                }
            }
            if let Some(pending) = layers.as_mut() {
                resolved = fetch_layers(&mut h.session, pending, &h.name, wanted_v1, wanted_v2);
                if resolved.is_some() {
                    *layers = None;
                }
            } else if resolved.is_none() {
                // Requests outstanding against peers that have gone are free.
                let live = h.session.live_peers();
                exchange.prune(&live);

                // Ask the peers that offered ut_metadata for the pieces still
                // missing, using the id each of them chose (BEP 10).
                let peers = h.session.metadata_peers();
                // A peer that holds the metadata announces its size, so the
                // exchange can be sized before the first piece arrives rather
                // than asking blindly (BEP 9).
                if exchange.total() == 0 {
                    if let Some((_, _, Some(size))) = peers.first().copied() {
                        if let Ok(sized) = underpass_engine::MetadataExchange::with_size(size) {
                            *exchange = sized;
                        }
                    }
                }
                let mut asked = 0;
                while let Some(piece) = exchange.next_request() {
                    if peers.is_empty() || asked >= peers.len() {
                        break;
                    }
                    let (peer, ext_id, _) = peers[asked % peers.len()];
                    asked += 1;
                    exchange.mark_requested(piece, peer);
                    let payload = underpass_wire::metadata::encode_request(piece);
                    if !h.session.send_extension(peer, ext_id, payload) {
                        exchange.peer_gone(peer);
                    }
                }

                // When every peer has refused, give up with a reason rather
                // than sitting in `metadata` forever (FR-13, FR-14).
                failed = exchange.is_exhausted();
            }
        }
        if failed {
            h.run = Run::Failed;
            h.reason = Some("no peer would send the metadata".into());
            underpass_log::error!("torrent {}: metadata exchange gave up", h.id);
        }
        // The metadata is in: rebuild the engine for it.
        if let Some(preview) = h.preview() {
            if let Some(mut torrent) = resolved {
                torrent.from_file = false;
                preserve_magnet_trackers(&mut torrent, &h.trackers);
                preview.finish(usable_preview(torrent).map(|torrent| {
                    underpass_model::command::PreparedTorrent {
                        suggested_dir: suggested_dir(policy, &torrent),
                        torrent: Arc::new(torrent),
                        peers: Arc::from(h.session.known_peers()),
                    }
                }));
            } else if failed {
                preview.finish(Err(h.reason.clone().unwrap_or_else(|| "Could not fetch metadata.".into())));
            }
        } else if let Some(torrent) = resolved {
            apply_metadata(h, torrent, store, policy);
        }
    }
}

pub(super) fn usable_preview(torrent: underpass_core::Torrent) -> Result<underpass_core::Torrent, String> {
    if torrent.compat.is_usable() {
        Ok(torrent)
    } else {
        Err("The torrent's v1 and v2 piece hashes disagree.".into())
    }
}

fn preserve_magnet_trackers(torrent: &mut underpass_core::Torrent, trackers: &[(String, usize)]) {
    use underpass_core::bencode::{encode, Value};

    if trackers.is_empty() {
        return;
    }
    // Keep the peer's original info bytes intact so the info hash survives a restart.
    let tiers = Value::List(vec![Value::List(
        trackers.iter().map(|(url, _)| Value::Bytes(url.as_bytes().into())).collect(),
    )]);
    if let Some(raw) = &mut torrent.metadata {
        let mut metainfo = b"d13:announce-list".to_vec();
        metainfo.extend(encode(&tiers));
        metainfo.extend_from_slice(&raw[1..]);
        *raw = metainfo;
    }
    torrent.announce_list = vec![trackers.iter().map(|(url, _)| url.clone()).collect()];
}

/// Whether fetched metadata is the torrent the magnet named (FR-21, FR-25).
///
/// A peer that answers with somebody else's `.torrent` would otherwise have it
/// added under this row, which is the metadata equivalent of a forged piece.
pub(super) fn metadata_matches(
    wanted_v1: [u8; 20],
    wanted_v2: Option<[u8; 20]>,
    t: &underpass_core::Torrent,
) -> bool {
    let v1 = wanted_v1 != [0u8; 20] && t.info_hash == wanted_v1;
    let v2 = wanted_v2.is_some_and(|wanted| t.info_hash_v2 == Some(wanted));
    v1 || v2
}

/// The reply to one metadata request: data when this client holds the torrent,
/// a refusal otherwise (FR-21).
///
/// A private torrent's metadata is never handed out (BEP 27), and a torrent
/// this client is still resolving has none to give.
pub(super) fn metadata_reply(h: &mut TorrentHandle, store: &Store, piece: u32) -> Vec<u8> {
    // BEP 9: a peer without the metadata, and a private torrent's peer, answer
    // a request with a reject rather than with silence, so the requester can
    // stop waiting on this connection.
    let Some(total) = h.info_size else {
        return underpass_wire::metadata::encode_reject(piece);
    };
    if h.is_private {
        return underpass_wire::metadata::encode_reject(piece);
    }
    if h.info_dict.is_none() {
        // Read it once, and only for a torrent a peer actually asked about.
        if let Ok(stored) = store.torrent(h.id) {
            if let Some(raw) = stored.metadata.as_deref() {
                h.info_dict = underpass_wire::metadata::info_dict_range(raw)
                    .map(|range| Arc::<[u8]>::from(&raw[range]));
            }
        }
    }
    let Some(info) = h.info_dict.as_deref() else {
        return underpass_wire::metadata::encode_reject(piece);
    };
    match underpass_wire::metadata::piece_range(total, piece) {
        Some((start, end)) => underpass_wire::metadata::encode_data(piece, total, &info[start..end]),
        // A piece past the end is refused rather than answered with nothing.
        None => underpass_wire::metadata::encode_reject(piece),
    }
}

/// Replace a magnet's placeholder engine with a real one built from the
/// metadata that arrived (FR-21).
pub(super) fn apply_metadata(
    h: &mut TorrentHandle,
    torrent: underpass_core::Torrent,
    store: &Store,
    policy: Option<&dyn underpass_plugin::DirectoryPolicy>,
) {
    // A magnet can resolve to a torrent that is already in the session; a
    // second row for the same torrent would make every id ambiguous (FR-25).
    if let Ok(Some(existing)) = store.find_by_info_hash(&torrent.info_hash) {
        h.run = Run::Failed;
        h.reason = Some(format!("already added as torrent {existing}"));
        if let Stage::Magnet { row, .. } = &mut h.stage {
            if let Some(row) = row.take() {
                let _ = store.remove_magnet(row);
            }
        }
        log_torrent(
            Level::Warn,
            &h.name,
            format_args!("resolved to a torrent already added as {existing}"),
        );
        return;
    }
    // The content is known now, so a magnet that named no folder gets the one
    // a folder rule picks for it. Nothing has been written anywhere yet.
    if std::mem::take(&mut h.auto_dir) {
        if let Some(dir) = suggested_dir(policy, &torrent) {
            log_torrent(Level::Debug, &torrent.name, format_args!("saving to {dir}"));
            h.download_dir = dir;
        }
    }
    let geometry = geometry_of(&torrent);
    let store_handle = match PieceStore::new(PathBuf::from(&h.download_dir), geometry.clone()) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            h.run = Run::Failed;
            h.reason = Some(format!("cannot open the data directory: {e}"));
            return;
        }
    };
    let present = vec![false; torrent.piece_count as usize];
    let engine = TorrentEngine::new(
        store_handle.clone(),
        &geometry,
        torrent.info_hash,
        torrent.v1_piece_hashes.clone(),
        client_id(),
    )
    .with_v2_hashes(torrent.v2_piece_hashes.clone());
    let (down, up) = h.session.limits();
    let config = h.session.shared().clone();
    h.session = new_session(engine, &config);
    h.session.set_limits(down, up);
    h.session.engine.seed_have(&present);
    // The metadata just arrived, so this torrent can now serve it to peers and
    // says how large it is in its handshakes (BEP 9).
    h.info_size = torrent
        .metadata
        .as_deref()
        .and_then(underpass_wire::metadata::info_dict_range)
        .map(|range| range.len() as u32);
    h.session.set_metadata_size(h.info_size);
    h.store = store_handle;
    h.info_hash = torrent.info_hash;
    h.name = torrent.name.clone();
    h.total_length = torrent.total_length;
    h.piece_count = torrent.piece_count;
    // Its size is known only now (FR-63).
    warn_if_short_of_space(h);
    h.files = torrent
        .files
        .iter()
        .map(|f| f.path.components().join("/"))
        .collect::<Vec<String>>()
        .into();
    // Sizes are published alongside the names so the multi-file view can show a
    // size per row without re-reading the torrent (FR-53).
    h.file_sizes = torrent
        .files
        .iter()
        .map(|f| f.length)
        .collect::<Vec<u64>>()
        .into();
    h.file_dirs = h
        .files
        .iter()
        .filter_map(|f| f.rsplit_once('/').map(|(d, _)| d.to_string()))
        .collect();
    let row = h.magnet_row();
    h.stage = Stage::Ready;
    h.reason = None;
    // The metadata made this a real torrent, so it is persisted (FR-28).
    match store.add_torrent(&torrent, &h.download_dir) {
        Ok(id) => {
            h.id = id;
            let _ = store.set_clean_shutdown(false);
            // Limits set while it was a magnet had no row to be saved in.
            save_limits(h, store);
            // Peers send metadata without trackers, so the magnet's, or the
            // ones it was given since, are saved beside it.
            if h.trackers != tracker_urls(&torrent) {
                if let Err(e) = store.set_trackers(id, &underpass_core::trackers::format(&h.trackers)) {
                    underpass_log::warn!("torrent {id}: could not save its trackers: {e}");
                }
            }
            // It is a torrent row now, so the pending magnet row goes.
            if let Some(row) = row {
                let _ = store.remove_magnet(row);
            }
        }
        // The magnet row stays, so the next start resolves it again.
        Err(e) => log_torrent(
            Level::Warn,
            &h.name,
            format_args!("could not record it: {e}"),
        ),
    }
    log_torrent(
        Level::Debug,
        &h.name,
        format_args!("metadata resolved, {} piece(s)", h.piece_count),
    );
}

/// Replace a torrent's trackers, save them, and announce to them on the
/// schedule each is due (FR-72). The torrent is left as it was when the list
/// cannot be saved.
pub(super) fn set_trackers(h: &mut TorrentHandle, store: &Store, trackers: &[(String, usize)]) {
    let text = underpass_core::trackers::format(trackers);
    let saved = match (h.persisted(), h.magnet_row()) {
        (true, _) => store.set_trackers(h.id, &text),
        (false, Some(row)) => store.set_magnet_trackers(row, &text),
        // A magnet whose row could not be saved lives only in memory.
        (false, None) => Ok(()),
    };
    if let Err(e) = saved {
        report_failure(format!("Could not change the trackers for \"{}\". {e}", h.name));
        return;
    }
    h.trackers = trackers.to_vec();
    // An announcer that is out on the network pool gets the list when it
    // comes back; until then the rows shown are the ones kept here.
    if let Some(mut announcer) = h.announcer.take() {
        sync_trackers(h, announcer.as_mut());
        h.announcer = Some(announcer);
    } else if !h.tracker_batch.is_empty() {
        let mut batch = std::mem::take(&mut h.tracker_batch);
        h.tracker_batch = trackers
            .iter()
            .map(|(url, tier)| match batch.iter().position(|t| t.url == *url) {
                Some(at) => underpass_plugin::TrackerStatus { tier: *tier, ..batch.swap_remove(at) },
                None => underpass_plugin::TrackerStatus {
                    url: url.clone(),
                    tier: *tier,
                    status: "Waiting to announce",
                    next_announce_in: 0,
                },
            })
            .collect();
    }
    // The count only: a tracker URL can carry a passkey (NFR-35).
    log_torrent(Level::Info, &h.name, format_args!("trackers changed, now {}", trackers.len()));
}

/// Save a torrent's speed and seeding limits as they are now.
pub(super) fn save_limits(h: &TorrentHandle, store: &Store) {
    let (ratio, seconds) = h.seeding.to_stored();
    let (down, up) = h.session.limits();
    if let Err(e) = store.set_limits(h.id, ratio, seconds, down, up) {
        underpass_log::warn!("torrent {}: could not save its limits: {e}", h.id);
    }
}

/// The most seeding time one pass may add. The clock runs on while the
/// computer sleeps, and that is not time spent seeding.
const LONGEST_PASS: f64 = 10.0;

/// Count the time spent seeding and stop the torrent at its limits (FR-10).
/// `elapsed` is the seconds since the last pass.
pub(super) fn apply_seeding_limits(h: &mut TorrentHandle, defaults: &SeedDefaults, elapsed: f64) {
    // Only a torrent whose every wanted piece is verified is seeding, which
    // is also what makes its ratio meaningful.
    if h.paused() || h.checking() || !h.session.engine.is_complete() {
        return;
    }
    h.seeded += elapsed.clamp(0.0, LONGEST_PASS);
    if let Some(reason) = defaults.reached(h.seeding, h.session.engine.ratio(), h.seeded as u64) {
        h.run = Run::Stopped;
        release_idle_torrent(h);
        underpass_log::info!("torrent {} stopped: {reason}", h.id);
        h.reason = Some(reason);
    }
}

/// Every transition of a torrent's stage and run state (A9): add, metadata,
/// pause and start, check, error, completion and move.
#[cfg(test)]
mod transitions {
    use super::*;
    use super::super::commands::{Discovery, handle_command};
    use super::super::plugins::PluginHost;
    use super::super::run_loop::{Publisher, record_progress};
    use super::super::storage::{add_magnet, add_parsed_with_start, move_torrent_data};
    use underpass_model::Command;

    const PIECE: usize = 16 * 1024;

    /// The check thread answers on one channel for the process, so the tests
    /// that check or move take turns.
    static CHECKS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Fixture {
        dir: PathBuf,
        torrent: underpass_core::Torrent,
        data: Vec<u8>,
        store: Store,
        engines: Vec<TorrentHandle>,
        publisher: Publisher,
        discovery: Discovery,
        plugins: PluginHost,
        next_magnet_id: i64,
    }

    impl Fixture {
        /// A two-piece, one-file torrent; with `on_disk` its data is already
        /// in the folder.
        fn new(tag: &str, on_disk: bool) -> Self {
            let data: Vec<u8> = (0..2 * PIECE).map(|i| (i * 7 % 251) as u8).collect();
            let mut raw = format!(
                "d4:infod6:lengthi{}e4:name4:data12:piece lengthi{PIECE}e6:pieces40:",
                data.len()
            )
            .into_bytes();
            for piece in data.chunks(PIECE) {
                raw.extend_from_slice(&underpass_hash::hash_piece_v1(piece));
            }
            raw.extend_from_slice(b"ee");
            let torrent = underpass_core::parse_torrent(&raw).unwrap();
            let dir = std::env::temp_dir().join(format!("underpass-a9-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            if on_disk {
                std::fs::write(dir.join("data"), &data).unwrap();
            }
            let config = underpass_engine::Config::shared();
            Self {
                dir,
                torrent,
                data,
                store: Store::open_in_memory().unwrap(),
                engines: Vec::new(),
                discovery: Discovery::new(&underpass_plugin::Registry::default(), false, &config),
                publisher: Publisher::new(None, config),
                plugins: PluginHost::new(underpass_plugin::Registry::default()),
                next_magnet_id: -1,
            }
        }

        fn add(&mut self, start: bool) -> i64 {
            add_parsed_with_start(
                &self.torrent,
                self.dir.to_str().unwrap(),
                &mut self.engines,
                &self.store,
                &self.publisher.config,
                start,
                Vec::new(),
                TorrentPriority::Normal,
            )
            .unwrap()
        }

        fn command(&mut self, command: Command) {
            handle_command(
                &command,
                &mut self.engines,
                &self.store,
                &mut self.publisher,
                &mut self.discovery,
                &mut self.plugins,
                &mut self.next_magnet_id,
            );
        }

        fn h(&mut self) -> &mut TorrentHandle {
            &mut self.engines[0]
        }

        fn saved_state(&self) -> TorrentState {
            self.store.torrent(self.engines[0].id).unwrap().state
        }

        /// Apply finished checks until the torrent's is in.
        fn finish_check(&mut self) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while self.engines[0].checking() {
                assert!(std::time::Instant::now() < deadline, "the check finishes");
                std::thread::sleep(std::time::Duration::from_millis(10));
                collect_checks(&mut self.engines, &self.store);
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.engines.clear();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_state_follows_the_stage_and_the_run_state() {
        let mut f = Fixture::new("derive", false);
        f.add(true);
        let h = f.h();
        assert_eq!(h.state(), TorrentState::Downloading);
        for (run, state) in [
            (Run::Paused, TorrentState::Paused),
            (Run::Stopped, TorrentState::Stopped),
            (Run::Failed, TorrentState::Error),
        ] {
            h.run = run;
            assert_eq!(h.state(), state);
            assert!(h.paused());
        }
        // A check shows over any run state, and holds the transfer.
        h.stage = Stage::Checking;
        assert_eq!(h.state(), TorrentState::Checking);
        h.run = Run::Running;
        assert_eq!(h.state(), TorrentState::Checking);
        assert!(h.paused());
    }

    #[test]
    fn an_added_torrent_runs_or_waits_as_asked() {
        let mut f = Fixture::new("add", false);
        f.add(true);
        assert!(matches!(f.h().stage, Stage::Ready));
        assert!(f.h().persisted());
        assert_eq!(f.h().state(), TorrentState::Downloading);
        assert_eq!(f.saved_state(), TorrentState::Downloading);

        let mut f = Fixture::new("add-paused", false);
        f.add(false);
        assert_eq!(f.h().run, Run::Paused);
        assert_eq!(f.h().state(), TorrentState::Paused);
        assert_eq!(f.saved_state(), TorrentState::Paused);
    }

    #[test]
    fn pause_and_start_change_only_the_run_state() {
        let mut f = Fixture::new("pause", true);
        let id = f.add(true);
        f.command(Command::Pause(id));
        assert_eq!(f.h().run, Run::Paused);
        assert_eq!(f.saved_state(), TorrentState::Paused);
        f.command(Command::Start(id));
        assert_eq!(f.h().run, Run::Running);
        assert!(matches!(f.h().stage, Stage::Ready));
        assert_eq!(f.saved_state(), TorrentState::Downloading);
    }

    #[test]
    fn a_magnet_becomes_a_torrent_with_its_metadata() {
        let mut f = Fixture::new("magnet", false);
        let uri = format!(
            "magnet:?xt=urn:btih:{}",
            f.torrent.info_hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let magnet = underpass_core::torrent::parse_magnet(&uri).unwrap();
        let dir = f.dir.to_str().unwrap().to_string();
        add_magnet(
            magnet, &uri, &mut f.engines, &f.store, &f.publisher.config, -1, Some(dir), false, None, None,
        );
        let row = f.h().magnet_row().expect("the magnet is saved");
        assert!(matches!(f.h().stage, Stage::Magnet { .. }));
        assert!(!f.h().persisted());
        assert_eq!(f.h().state(), TorrentState::Metadata);
        assert_eq!(f.store.list_magnets().unwrap()[0].0, row);

        let torrent = f.torrent.clone();
        apply_metadata(&mut f.engines[0], torrent, &f.store, None);
        assert!(matches!(f.h().stage, Stage::Ready));
        assert!(f.h().id > 0, "it has a torrent row");
        assert_eq!(f.h().state(), TorrentState::Downloading);
        assert!(f.store.list_magnets().unwrap().is_empty(), "the magnet row went");
    }

    #[cfg(feature = "tracker")]
    #[test]
    fn edited_trackers_are_saved_and_used() {
        let list = |items: &[(&str, usize)]| -> underpass_core::TrackerList {
            items.iter().map(|(url, tier)| (url.to_string(), *tier)).collect()
        };
        let mut f = Fixture::new("trackers", false);
        let id = f.add(false);
        f.plugins.registry.add(underpass_plugin_tracker::Builtin).unwrap();
        f.plugins.init(&[], &f.store, &f.publisher).unwrap();
        f.plugins.install(&mut f.engines, false);
        assert!(f.h().to_row((0, 0)).trackers.is_empty());

        // One without trackers can be given some, and the announcer has them.
        let trackers = list(&[("http://a.invalid/x", 0), ("udp://b.invalid:1", 1)]);
        f.command(Command::SetTrackers { id, trackers: trackers.clone() });
        assert_eq!(f.h().announcer.as_ref().unwrap().tracker_statuses().len(), 2);
        let rows = f.h().to_row((0, 0)).trackers;
        assert_eq!(rows.iter().map(|t| (t.url.clone(), t.tier)).collect::<Vec<_>>(), trackers);
        let restored = |f: &Fixture| {
            let saved = f.store.torrent(id).unwrap();
            TorrentHandle::restore(&f.store, &saved, &f.dir, &f.publisher.config).unwrap().trackers
        };
        assert_eq!(restored(&f), trackers);

        // Edited while an announce is out: the rows change at once, and the
        // announcer gets the list when it is back.
        f.h().run = Run::Running;
        let away = f.h().announcer.take().unwrap();
        f.h().tracker_batch = away.tracker_statuses();
        let trackers = list(&[("udp://b.invalid:1", 0), ("http://c.invalid/", 0)]);
        f.command(Command::SetTrackers { id, trackers: trackers.clone() });
        let rows = f.h().to_row((0, 0)).trackers;
        assert_eq!(rows.iter().map(|t| (t.url.clone(), t.tier)).collect::<Vec<_>>(), trackers);
        let (tx, rx) = mpsc::channel();
        let key = f.h().key;
        tx.send(super::super::AnnounceDone {
            key,
            announcer: away,
            found: Vec::new(),
            ok_before: 0,
            network_revision: underpass_net::stack().revision(),
        })
        .unwrap();
        super::super::collect_announces(&mut f.engines, &rx);
        let urls: Vec<String> =
            f.h().announcer.as_ref().unwrap().tracker_statuses().into_iter().map(|t| t.url).collect();
        assert_eq!(urls, ["udp://b.invalid:1", "http://c.invalid/"]);

        // Emptied stays empty after a restart.
        f.command(Command::SetTrackers { id, trackers: Vec::new() });
        assert!(restored(&f).is_empty());
        assert!(f.h().to_row((0, 0)).trackers.is_empty());
    }

    #[test]
    fn a_magnets_trackers_outlive_a_restart_and_its_metadata() {
        let mut f = Fixture::new("magnet-trackers", false);
        let uri = format!(
            "magnet:?xt=urn:btih:{}&tr=http%3A%2F%2Fa.invalid%2Fx",
            f.torrent.info_hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let dir = f.dir.to_str().unwrap().to_string();
        let add = |f: &mut Fixture, saved_row| {
            let magnet = underpass_core::torrent::parse_magnet(&uri).unwrap();
            let dir = Some(dir.clone());
            add_magnet(magnet, &uri, &mut f.engines, &f.store, &f.publisher.config, -1, dir, false, saved_row, None);
        };
        add(&mut f, None);
        assert_eq!(f.h().trackers, [("http://a.invalid/x".to_string(), 0)]);
        let trackers = vec![("http://b.invalid/".to_string(), 0), ("http://c.invalid/".to_string(), 1)];
        f.command(Command::SetTrackers { id: -1, trackers: trackers.clone() });

        let row = f.h().magnet_row();
        f.engines.clear();
        add(&mut f, row);
        assert_eq!(f.h().trackers, trackers, "restored with the edit");

        let torrent = f.torrent.clone();
        apply_metadata(&mut f.engines[0], torrent, &f.store, None);
        let saved = f.store.torrent(f.engines[0].id).unwrap();
        let restored = TorrentHandle::restore(&f.store, &saved, &f.dir, &f.publisher.config).unwrap();
        assert_eq!(restored.trackers, trackers, "saved with the torrent");
    }

    /// A peer source that records the swarms it is told about, and finds
    /// one peer in each swarm it is asked to poll for.
    struct FakeSource(std::sync::Arc<std::sync::Mutex<Vec<[u8; 20]>>>);

    impl underpass_plugin::PeerSource for FakeSource {
        fn started(&mut self, hash: [u8; 20]) {
            self.0.lock().unwrap().push(hash);
        }
        fn stopped(&mut self, hash: [u8; 20]) {
            self.0.lock().unwrap().retain(|h| *h != hash);
        }
        fn poll(&mut self, swarms: &[underpass_plugin::Swarm], found: &mut dyn FnMut([u8; 20], std::net::SocketAddr)) {
            for (i, s) in swarms.iter().enumerate() {
                found(s.hash, std::net::SocketAddr::from(([1, 0, 0, 1 + i as u8], 6881)));
            }
        }
        fn shutdown(&mut self) {}
    }

    #[test]
    fn a_hybrid_magnet_is_in_both_swarms() {
        let mut f = Fixture::new("both-swarms", false);
        let v1 = [0x42u8; 20];
        let v2 = [0x77u8; 32];
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let uri = format!("magnet:?xt=urn:btih:{}&xt=urn:btmh:1220{}", hex(&v1), hex(&v2));
        let magnet = underpass_core::torrent::parse_magnet(&uri).unwrap();
        let dir = f.dir.to_str().unwrap().to_string();
        add_magnet(magnet, &uri, &mut f.engines, &f.store, &f.publisher.config, -1, Some(dir), false, None, None);
        f.plugins.install(&mut f.engines, false);
        let mut short = [0u8; 20];
        short.copy_from_slice(&v2[..20]);
        assert_eq!(f.h().swarms(), vec![v1, short]);
        assert!(f.h().session.serves(v1) && f.h().session.serves(short), "peers may name either hash");

        let joined = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        f.discovery.sources.push(Box::new(FakeSource(joined.clone())));
        f.discovery.poll(&mut f.engines);
        assert_eq!(*joined.lock().unwrap(), vec![v1, short], "the DHT and LSD join both swarms");
        assert_eq!(f.h().session.known_peers().len(), 2, "a peer found in either swarm reaches the torrent");

        let h = f.engines.remove(0);
        f.discovery.stopped(&h);
        assert!(joined.lock().unwrap().is_empty(), "a removed hybrid leaves both swarms");
    }

    #[test]
    fn a_magnet_for_a_torrent_already_added_fails() {
        let mut f = Fixture::new("magnet-dup", false);
        f.add(true);
        let uri = format!(
            "magnet:?xt=urn:btih:{}",
            f.torrent.info_hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let magnet = underpass_core::torrent::parse_magnet(&uri).unwrap();
        // The add itself refuses a hash already in the session, so the
        // magnet is resolved against a second store that has the torrent.
        let dir = f.dir.to_str().unwrap().to_string();
        let mut magnets = Vec::new();
        let other = Store::open_in_memory().unwrap();
        add_magnet(magnet, &uri, &mut magnets, &other, &f.publisher.config, -1, Some(dir), false, None, None);
        other.add_torrent(&f.torrent, f.dir.to_str().unwrap()).unwrap();
        apply_metadata(&mut magnets[0], f.torrent.clone(), &other, None);
        assert_eq!(magnets[0].run, Run::Failed);
        assert_eq!(magnets[0].state(), TorrentState::Error);
        assert_eq!(magnets[0].magnet_row(), None, "its magnet row went");
        assert!(other.list_magnets().unwrap().is_empty());
    }

    #[test]
    fn a_check_holds_the_torrent_and_keeps_a_pause_made_during_it() {
        let _turn = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = Fixture::new("check", true);
        let id = f.add(true);
        // Both pieces recorded as stored, the second spoilt on disk since.
        f.h().session.engine.seed_have(&[true, true]);
        let mut spoilt = f.data.clone();
        spoilt[PIECE] ^= 0xff;
        std::fs::write(f.dir.join("data"), &spoilt).unwrap();
        f.command(Command::Reverify(id));
        assert!(f.h().checking());
        assert_eq!(f.h().state(), TorrentState::Checking);
        // A pause during the check shows once it ends.
        f.command(Command::Pause(id));
        assert_eq!(f.h().state(), TorrentState::Checking);
        f.finish_check();
        assert!(matches!(f.h().stage, Stage::Ready));
        assert_eq!(f.h().state(), TorrentState::Paused);
        assert_eq!(f.h().session.engine.stored(), [true, false], "the bad piece is dropped");
        assert!(!f.h().done);
        assert_eq!(f.store.piece_presence(id).unwrap(), [true, false]);
        assert_eq!(f.saved_state(), TorrentState::Paused);
        f.command(Command::Start(id));
        assert_eq!(f.h().state(), TorrentState::Downloading);
    }

    #[test]
    fn a_check_of_a_stopped_torrent_ends_paused() {
        let _turn = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = Fixture::new("check-failed", true);
        let id = f.add(true);
        f.h().run = Run::Failed;
        f.command(Command::Reverify(id));
        f.finish_check();
        assert_eq!(f.h().run, Run::Paused);
    }

    #[test]
    fn a_disk_failure_stops_the_torrent_until_it_is_started() {
        let mut f = Fixture::new("error", true);
        let id = f.add(true);
        note_disk_failure(&mut f.engines[0], &f.store, "the file vanished".into());
        assert_eq!(f.h().run, Run::Failed);
        assert_eq!(f.h().state(), TorrentState::Error);
        assert_eq!(f.h().reason.as_deref(), Some("the file vanished"));
        assert_eq!(f.saved_state(), TorrentState::Error);
        f.command(Command::Start(id));
        assert_eq!(f.h().run, Run::Running);
        assert_eq!(f.h().reason, None);
        assert_eq!(f.saved_state(), TorrentState::Downloading);
    }

    #[test]
    fn completion_is_recorded_once() {
        let mut f = Fixture::new("complete", false);
        f.add(true);
        assert!(!f.h().done);
        f.h().session.engine.seed_have(&[true, true]);
        let report = underpass_engine::SessionReport {
            completed: true,
            ..Default::default()
        };
        record_progress(&mut f.engines[0], &report, &f.store);
        assert!(f.h().done);
        assert!(f.h().completed_unannounced, "the completed announce is owed");
        assert_eq!(f.h().state(), TorrentState::Seeding);
        f.h().completed_unannounced = false;
        record_progress(&mut f.engines[0], &report, &f.store);
        assert!(!f.h().completed_unannounced, "recorded once");
    }

    #[test]
    fn seeding_limits_stop_a_finished_torrent_and_are_saved() {
        use underpass_core::SeedLimit;
        let mut f = Fixture::new("seed-limits", false);
        let id = f.add(true);
        let hour = SeedDefaults { ratio: None, seconds: Some(15) };
        apply_seeding_limits(f.h(), &hour, 10.0);
        assert_eq!(f.h().seeded, 0.0, "a download is not seeding");

        f.h().session.engine.seed_have(&[true, true]);
        apply_seeding_limits(f.h(), &hour, 3600.0);
        assert_eq!(f.h().seeded, LONGEST_PASS, "sleep is not seeding");
        assert_eq!(f.h().state(), TorrentState::Seeding);
        super::super::run_loop::persist_state(&f.engines, &f.store);
        assert_eq!(f.store.torrent(id).unwrap().seeded_secs, 10);

        // Its own "no limit" overrides the default, and is saved with the
        // speed limits; changing only those leaves it alone.
        let seeding = SeedLimits { ratio: SeedLimit::At(2.0), seconds: SeedLimit::Off };
        f.command(Command::SetLimits { id, seeding, download: Some(5000), upload: None });
        f.command(Command::SetSpeedLimits { id, download: Some(6000), upload: Some(7000) });
        let saved = f.store.torrent(id).unwrap();
        assert_eq!(SeedLimits::from_stored(saved.ratio_limit, saved.seeding_time_limit), seeding);
        assert_eq!((saved.dl_limit, saved.ul_limit), (Some(6000), Some(7000)));
        assert_eq!(f.h().session.limits(), (Some(6000), Some(7000)));
        apply_seeding_limits(f.h(), &hour, 10.0);
        assert_eq!(f.h().state(), TorrentState::Seeding);

        // Following the default again, it has seeded long enough.
        f.command(Command::SetLimits { id, seeding: SeedLimits::default(), download: None, upload: None });
        apply_seeding_limits(f.h(), &hour, 0.25);
        assert_eq!(f.h().state(), TorrentState::Stopped);
        assert!(f.h().reason.as_deref().is_some_and(|r| r.starts_with("seeding time limit")));
    }

    #[test]
    fn a_move_checks_and_carries_on_from_the_new_folder() {
        let _turn = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = Fixture::new("move", true);
        f.add(true);
        let to = f.dir.join("moved");
        std::fs::create_dir_all(&to).unwrap();
        move_torrent_data(&mut f.engines[0], to.to_str().unwrap(), &f.store).unwrap();
        assert!(f.h().checking());
        assert!(f.h().reason.as_deref().is_some_and(|r| r.starts_with("moving to")));
        f.finish_check();
        assert!(matches!(f.h().stage, Stage::Ready));
        assert_eq!(f.h().run, Run::Running);
        assert_eq!(f.h().download_dir, to.display().to_string());
        assert_eq!(std::fs::read(to.join("data")).unwrap(), f.data);
        assert_eq!(f.h().reason, None);
    }
}
