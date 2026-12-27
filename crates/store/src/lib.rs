//! Session persistence in a single SQLite database (FR-28, C-5).
//!
//! One file holds torrents, files, piece state, peers, and settings, so a
//! restore needs no sidecar index and there is one checkpoint and one recovery
//! path (D-5). WAL mode keeps writes append-only and fast; piece state is
//! written in batches because a per-piece commit would dominate disk cost.
#![forbid(unsafe_code)]

use underpass_core::torrent::{Compat, Torrent};
use underpass_core::{FilePriority, PeerAddr, PeerSource, TorrentPriority, TorrentState};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("corrupt stored torrent: {0}")]
    Corrupt(&'static str),
    #[error("torrent {0} not found")]
    NotFound(i64),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("the session database is schema version {found}, newer than this build understands ({supported}); use a newer Underpass or a fresh data folder")]
    TooNew { found: u32, supported: u32 },
}

/// The schema version this build writes and understands. A database with a
/// higher `user_version` came from a newer build and is refused rather than
/// written to, since this build could corrupt what it does not know.
pub const SCHEMA_VERSION: u32 = 4;

/// Seconds since the Unix epoch, the timestamp unit used in the schema.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A torrent row as stored, with its piece bitfield materialised lazily.
pub struct StoredTorrent {
    pub id: i64,
    pub priority: TorrentPriority,
    pub info_hash: [u8; 20],
    pub info_hash_v2: Option<[u8; 20]>,
    pub compat: Compat,
    pub name: String,
    pub download_dir: String,
    pub metadata: Option<Vec<u8>>,
    pub piece_length: u32,
    pub piece_count: u32,
    pub total_length: u64,
    pub v1_piece_hashes: Vec<[u8; 20]>,
    pub state: TorrentState,
    pub reason: Option<String>,
    pub downloaded: u64,
    pub uploaded: u64,
    pub added_at: i64,
    pub completed_at: Option<i64>,
    /// Null follows the default and a negative value is no limit, as for
    /// `seeding_time_limit` (`underpass_core::SeedLimits::from_stored`).
    pub ratio_limit: Option<f64>,
    pub seeding_time_limit: Option<i64>,
    /// Seconds spent seeding so far.
    pub seeded_secs: u64,
    pub dl_limit: Option<u64>,
    pub ul_limit: Option<u64>,
    /// The tracker list in place of the metadata's own, as
    /// `underpass_core::trackers` writes it; `None` when there is none.
    pub trackers: Option<String>,
    pub is_private: bool,
    pub clean_shutdown: bool,
}

impl StoredTorrent {
    /// Rebuild a `Torrent` for the wire and disk layers.
    pub fn to_torrent(&self) -> Result<Torrent, StoreError> {
        // Re-parse stored metadata when it is available, so the file layout
        // comes from the original torrent rather than a lossy reconstruction.
        if let Some(ref raw) = self.metadata {
            if let Ok(t) = underpass_core::torrent::parse_torrent(raw) {
                return Ok(t);
            }
        }
        Err(StoreError::Corrupt("metadata missing or unparseable"))
    }
}

/// A peer row as stored: where to reach it, and the id it announced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPeer {
    pub addr: PeerAddr,
    pub peer_id: Option<[u8; 20]>,
}

/// The single database handle.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (creating if needed) the session database and apply the schema
    /// from REQUIREMENTS.md §5.1.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(&conn)?;
        Ok(Self { conn })
    }

    /// Open an in-memory database, for tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(&conn)?;
        Ok(Self { conn })
    }

    fn init(conn: &Connection) -> Result<(), StoreError> {
        // WAL survives a process crash; NORMAL synchronous still fsyncs at
        // checkpoints (FR-30, NFR-21).
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA journal_size_limit = 4194304;",
        )?;
        let found: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(StoreError::TooNew { found, supported: SCHEMA_VERSION });
        }
        let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let existing: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'torrent')",
            [],
            |row| row.get(0),
        )?;
        tx.execute_batch(SCHEMA)?;
        let version: u32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        // Earlier sessions were unversioned and constrained priority values
        // to the options available at the time.
        if version == 0 {
            if existing {
                let has_priority: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('torrent') WHERE name = 'priority')",
                    [],
                    |row| row.get(0),
                )?;
                if has_priority {
                    tx.execute_batch(
                        "ALTER TABLE torrent RENAME COLUMN priority TO old_priority;
                         ALTER TABLE torrent ADD COLUMN priority INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN 0 AND 2);
                         UPDATE torrent SET priority = old_priority WHERE old_priority != 0;
                         ALTER TABLE torrent DROP COLUMN old_priority;",
                    )?;
                } else {
                    tx.execute_batch(
                        "ALTER TABLE torrent ADD COLUMN priority INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN 0 AND 2);",
                    )?;
                }
                tx.execute_batch(
                    "ALTER TABLE file_priority RENAME COLUMN priority TO old_priority;
                     ALTER TABLE file_priority ADD COLUMN priority INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN 0 AND 3);
                     UPDATE file_priority SET priority = old_priority WHERE old_priority != 0;
                     ALTER TABLE file_priority DROP COLUMN old_priority;",
                )?;
            }
            tx.pragma_update(None, "user_version", 1)?;
        }
        // Version 2 records whether a pending magnet's folder was chosen.
        if version < 2 {
            let has_auto_dir: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('magnet') WHERE name = 'auto_dir')",
                [],
                |row| row.get(0),
            )?;
            if !has_auto_dir {
                tx.execute_batch(
                    "ALTER TABLE magnet ADD COLUMN auto_dir INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            tx.pragma_update(None, "user_version", 2)?;
        }
        // Version 3 records how long each torrent has seeded, and gives a
        // negative seeding limit the meaning "none".
        if version < 3 {
            let has_seeded: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('torrent') WHERE name = 'seeded_secs')",
                [],
                |row| row.get(0),
            )?;
            if !has_seeded {
                tx.execute_batch(
                    "ALTER TABLE torrent ADD COLUMN seeded_secs INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            tx.pragma_update(None, "user_version", 3)?;
        }
        // Version 4 lets a torrent or a pending magnet have a tracker list
        // other than the one it came with.
        if version < 4 {
            for table in ["torrent", "magnet"] {
                let has_trackers: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'trackers')",
                    [table],
                    |row| row.get(0),
                )?;
                if !has_trackers {
                    tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN trackers TEXT;"))?;
                }
            }
            tx.pragma_update(None, "user_version", 4)?;
        }
        // A new migration step must raise SCHEMA_VERSION with it.
        tx.commit()?;
        Ok(())
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Flush the WAL into the main database file (FR-30, NFR-29).
    pub fn checkpoint(&self) -> Result<(), StoreError> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(StoreError::Sqlite)?;
        Ok(())
    }

    // ---- torrents -------------------------------------------------------

    /// Insert a new torrent and its files and piece rows, returning its id
    /// (FR-28). Piece rows are created lazily for large torrents to keep the
    /// initial transaction small.
    pub fn add_torrent(&self, t: &Torrent, download_dir: &str) -> Result<i64, StoreError> {
        self.add_torrent_with_priorities(
            t, download_dir, &[], TorrentState::Paused, TorrentPriority::Normal,
        )
    }

    pub fn add_torrent_with_priorities(
        &self,
        t: &Torrent,
        download_dir: &str,
        priorities: &[FilePriority],
        state: TorrentState,
        priority: TorrentPriority,
    ) -> Result<i64, StoreError> {
        if !priorities.is_empty() && priorities.len() != t.files.len() {
            return Err(StoreError::Corrupt("file priorities do not match the file list"));
        }
        let tx = self.conn.unchecked_transaction()?;
        let compat = match t.compat {
            Compat::V1 => "v1",
            Compat::V2 => "v2",
            Compat::Hybrid => "hybrid",
            Compat::HybridUnreconcilable => "hybrid_unreconcilable",
        };
        tx.execute(
            "INSERT INTO torrent (
                info_hash, info_hash_v2, compat, name, source, metadata,
                total_length, piece_length, piece_count,
                v1_piece_hashes, v2_piece_hashes, download_dir, added_at,
                state, reason, is_private, priority
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16)",
            params![
                t.info_hash.as_slice(),
                t.info_hash_v2.map(|h| h.to_vec()),
                compat,
                t.name,
                if t.from_file { "file" } else { "magnet" },
                t.metadata,
                t.total_length as i64,
                i64::from(t.piece_length),
                i64::from(t.piece_count),
                hashes_to_blob(&t.v1_piece_hashes),
                // The v2_piece_hashes column held 16-byte truncated roots, a
                // misreading of BEP 52. It stays in schema 2 and is written
                // empty; v2 layers get their own table with A6.
                Vec::<u8>::new(),
                download_dir,
                now(),
                state.as_str(),
                t.is_private as i32,
                priority as u8,
            ],
        )?;
        let id = tx.last_insert_rowid();

        {
            let mut stmt = tx.prepare(
                "INSERT INTO file (torrent_id, idx, path, length, offset, piece_start, piece_end)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (i, f) in t.files.iter().enumerate() {
                let path = f.path.components().join("/");
                stmt.execute(params![
                    id,
                    i as i64,
                    path,
                    f.length as i64,
                    f.offset as i64,
                    i64::from(f.piece_start),
                    i64::from(f.piece_end),
                ])?;
            }
        }

        {
            let mut stmt = tx.prepare(
                "INSERT INTO file_priority (torrent_id, idx, priority) VALUES (?1, ?2, ?3)",
            )?;
            for (i, priority) in priorities.iter().enumerate().filter(|(_, p)| **p != FilePriority::Normal) {
                stmt.execute(params![id, i as i64, *priority as u8])?;
            }
        }

        {
            let mut stmt = tx.prepare("INSERT INTO piece (torrent_id, idx, present) VALUES (?1, ?2, 0)")?;
            for i in 0..t.piece_count {
                stmt.execute(params![id, i64::from(i)])?;
            }
        }

        tx.commit()?;
        Ok(id)
    }

    pub fn file_priorities(&self, id: i64, count: usize) -> Result<Vec<FilePriority>, StoreError> {
        let mut priorities = vec![FilePriority::Normal; count];
        let mut stmt = self.conn.prepare("SELECT idx, priority FROM file_priority WHERE torrent_id = ?1")?;
        let rows = stmt.query_map([id], |row| Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?)))?;
        for row in rows {
            let (index, value) = row?;
            let slot = priorities.get_mut(index).ok_or(StoreError::Corrupt("invalid file index"))?;
            *slot = FilePriority::ALL.into_iter().find(|&priority| priority as usize == value)
                .ok_or(StoreError::Corrupt("invalid file priority"))?;
        }
        Ok(priorities)
    }

    /// A newly selected file may have lived only in the boundary cache.
    /// Change its priority and invalidate its pieces in the same transaction.
    pub fn set_file_priority(
        &self,
        id: i64,
        index: usize,
        priority: FilePriority,
        invalidate: std::ops::Range<usize>,
    ) -> Result<(), StoreError> {
        self.set_file_priorities(id, &[index], priority, &[invalidate])
    }

    pub fn set_file_priorities(
        &self,
        id: i64,
        files: &[usize],
        priority: FilePriority,
        invalidate: &[std::ops::Range<usize>],
    ) -> Result<(), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut update_priority = tx.prepare(
                "INSERT INTO file_priority (torrent_id, idx, priority) VALUES (?1, ?2, ?3)
                 ON CONFLICT(torrent_id, idx) DO UPDATE SET priority = excluded.priority",
            )?;
            for &file in files {
                update_priority.execute(params![id, file as i64, priority as u8])?;
            }
            let mut clear_pieces = tx.prepare(
                "UPDATE piece SET present = 0 WHERE torrent_id = ?1 AND idx >= ?2 AND idx < ?3",
            )?;
            for range in invalidate.iter().filter(|range| !range.is_empty()) {
                clear_pieces.execute(params![id, range.start as i64, range.end as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every stored torrent, newest first.
    pub fn list_torrents(&self) -> Result<Vec<StoredTorrent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, info_hash, info_hash_v2, compat, name, download_dir, metadata,
                    piece_length, piece_count, total_length, v1_piece_hashes, v2_piece_hashes,
                    state, reason, downloaded, uploaded, added_at, completed_at,
                    ratio_limit, seeding_time_limit, dl_limit, ul_limit, is_private, clean_shutdown, priority, seeded_secs, trackers
             FROM torrent ORDER BY added_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], row_to_torrent)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn torrent(&self, id: i64) -> Result<StoredTorrent, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, info_hash, info_hash_v2, compat, name, download_dir, metadata,
                    piece_length, piece_count, total_length, v1_piece_hashes, v2_piece_hashes,
                    state, reason, downloaded, uploaded, added_at, completed_at,
                    ratio_limit, seeding_time_limit, dl_limit, ul_limit, is_private, clean_shutdown, priority, seeded_secs, trackers
             FROM torrent WHERE id = ?1",
        )?;
        stmt.query_row(params![id], row_to_torrent)
            .optional()?
            .ok_or(StoreError::NotFound(id))
    }

    /// Look up a torrent by its v1 info hash, used to avoid duplicates
    /// (FR-25).
    pub fn find_by_info_hash(&self, hash: &[u8; 20]) -> Result<Option<i64>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM torrent WHERE info_hash = ?1 LIMIT 1")?;
        let id: Option<i64> = stmt
            .query_row(params![hash.as_slice()], |r| r.get(0))
            .optional()?;
        Ok(id)
    }

    pub fn set_torrent_priority(&self, id: i64, priority: TorrentPriority) -> Result<(), StoreError> {
        let updated = self.conn.execute(
            "UPDATE torrent SET priority = ?2 WHERE id = ?1",
            params![id, priority as u8],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(id));
        }
        Ok(())
    }

    /// Replace a torrent's tracker list, in the form
    /// `underpass_core::trackers` writes. Its metadata is left as it came.
    pub fn set_trackers(&self, id: i64, trackers: &str) -> Result<(), StoreError> {
        let updated = self.conn.execute(
            "UPDATE torrent SET trackers = ?2 WHERE id = ?1",
            params![id, trackers],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(id));
        }
        Ok(())
    }

    pub fn set_state(
        &self,
        id: i64,
        state: TorrentState,
        reason: Option<&str>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET state = ?2, reason = ?3 WHERE id = ?1",
            params![id, state.as_str(), reason],
        )?;
        Ok(())
    }

    pub fn set_counters(
        &self,
        id: i64,
        downloaded: u64,
        uploaded: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET downloaded = ?2, uploaded = ?3 WHERE id = ?1",
            params![id, downloaded as i64, uploaded as i64],
        )?;
        Ok(())
    }

    /// Record how long a torrent has seeded, in seconds.
    pub fn set_seeded_secs(&self, id: i64, seconds: u64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET seeded_secs = ?2 WHERE id = ?1",
            params![id, seconds as i64],
        )?;
        Ok(())
    }

    pub fn set_limits(
        &self,
        id: i64,
        ratio: Option<f64>,
        seeding_time: Option<i64>,
        dl: Option<u64>,
        ul: Option<u64>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET ratio_limit = ?2, seeding_time_limit = ?3,
                    dl_limit = ?4, ul_limit = ?5 WHERE id = ?1",
            params![
                id,
                ratio,
                seeding_time,
                dl.map(|v| v as i64),
                ul.map(|v| v as i64)
            ],
        )?;
        Ok(())
    }

    pub fn set_download_dir(&self, id: i64, dir: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET download_dir = ?2 WHERE id = ?1",
            params![id, dir],
        )?;
        Ok(())
    }

    /// Mark a torrent complete and stamp the completion time (FR-10).
    pub fn mark_complete(&self, id: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET completed_at = ?2, state = 'seeding' WHERE id = ?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// Remove a torrent. `delete_data` is the caller's business, since the
    /// store does not touch the filesystem (FR-6).
    pub fn remove_torrent(&self, id: i64) -> Result<(), StoreError> {
        // ON DELETE CASCADE clears file, piece, and peer rows.
        self.conn
            .execute("DELETE FROM torrent WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Record that the process shut down cleanly. Anything left `false` is
    /// re-verified on the next start (NFR-22).
    pub fn set_clean_shutdown(&self, clean: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET clean_shutdown = ?1",
            params![clean as i32],
        )?;
        Ok(())
    }

    /// Set one torrent's clean-shutdown flag, for a torrent whose check was
    /// cut short and so must be checked again on the next start (NFR-22).
    pub fn set_torrent_clean(&self, id: i64, clean: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE torrent SET clean_shutdown = ?2 WHERE id = ?1",
            params![id, clean as i32],
        )?;
        Ok(())
    }

    // ---- piece state ----------------------------------------------------

    /// Replace the recorded presence bits for a torrent, used after
    /// verification (FR-7, FR-31).
    pub fn set_piece_presence(
        &self,
        id: i64,
        present: &[bool],
    ) -> Result<(), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE piece SET present = ?2 WHERE torrent_id = ?1 AND idx = ?3")?;
            for (i, p) in present.iter().enumerate() {
                stmt.execute(params![id, *p as i32, i as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark a single piece present after it has been written and verified.
    pub fn mark_piece_present(&self, id: i64, index: u32) -> Result<(), StoreError> {
        self.mark_pieces_present(id, &[index])
    }

    /// Mark several pieces present in one transaction, once their data is
    /// durable on disk. One commit per piece cost a WAL append and a sync
    /// each; a batch costs one.
    pub fn mark_pieces_present(&self, id: i64, pieces: &[u32]) -> Result<(), StoreError> {
        if pieces.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("UPDATE piece SET present = 1 WHERE torrent_id = ?1 AND idx = ?2")?;
            for &index in pieces {
                stmt.execute(params![id, i64::from(index)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The presence bitmap for a torrent.
    pub fn piece_presence(&self, id: i64) -> Result<Vec<bool>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT idx, present FROM piece WHERE torrent_id = ?1 ORDER BY idx")?;
        let rows = stmt.query_map(params![id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i32>(1)? != 0))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (idx, present) = r?;
            // The bitmap is dense by construction; a gap means corruption.
            if idx as usize != out.len() {
                out.resize(idx as usize, false);
            }
            out.push(present);
        }
        Ok(out)
    }

    /// Count of present pieces, for the status bar and completion test.
    pub fn completed_piece_count(&self, id: i64) -> Result<u32, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM piece WHERE torrent_id = ?1 AND present = 1",
            params![id],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    // ---- peers ----------------------------------------------------------

    /// Record a peer address, replacing any earlier sighting (FR-25).
    pub fn upsert_peer(
        &self,
        source: PeerSource,
        torrent_id: Option<i64>,
        addr: PeerAddr,
        peer_id: Option<&[u8; 20]>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO peer (source, torrent_id, addr, peer_id, flags, last_seen)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)
             ON CONFLICT(source, torrent_id, addr)
             DO UPDATE SET last_seen = excluded.last_seen,
                           peer_id = COALESCE(excluded.peer_id, peer.peer_id)",
            params![
                source.as_str(),
                torrent_id,
                addr.to_storage(),
                peer_id.map(|p| p.to_vec()),
                now()
            ],
        )?;
        Ok(())
    }

    /// Peers known for a torrent, newest first: address plus peer id when
    /// the peer has identified itself.
    pub fn peers_for(&self, torrent_id: i64) -> Result<Vec<StoredPeer>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT addr, peer_id FROM peer WHERE torrent_id = ?1 ORDER BY last_seen DESC",
        )?;
        let rows = stmt.query_map(params![torrent_id], |r| {
            let addr: String = r.get(0)?;
            let pid: Option<Vec<u8>> = r.get(1)?;
            let parsed = PeerAddr::from_storage(&addr);
            let pid = pid.and_then(|v| {
                if v.len() == 20 {
                    let mut a = [0u8; 20];
                    a.copy_from_slice(&v);
                    Some(a)
                } else {
                    None
                }
            });
            Ok((parsed, pid))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (addr, peer_id) = r?;
            if let Some(addr) = addr {
                out.push(StoredPeer { addr, peer_id });
            }
        }
        Ok(out)
    }

    /// Drop stale peer rows older than `max_age` seconds (§5.1 says peer rows
    /// are session-scoped, so this bounds their growth).
    pub fn prune_peers(&self, max_age: i64) -> Result<usize, StoreError> {
        let n = self.conn.execute(
            "DELETE FROM peer WHERE last_seen < ?1",
            params![now() - max_age],
        )?;
        Ok(n)
    }

    // ---- magnets --------------------------------------------------------

    /// Record a magnet whose metadata has not arrived yet (FR-2, FR-28).
    ///
    /// A magnet has no `.torrent` to store, so it lives in its own table until
    /// the metadata lands and it becomes a torrent row. Returns its id.
    ///
    /// `auto_dir` says the add named no folder, so `download_dir` is only a
    /// fallback that a folder rule may replace once the content is known.
    pub fn add_magnet(
        &self,
        uri: &str,
        download_dir: &str,
        auto_dir: bool,
    ) -> Result<i64, StoreError> {
        self.conn.execute(
            "INSERT INTO magnet (uri, download_dir, added_at, auto_dir) VALUES (?1, ?2, ?3, ?4)",
            params![uri, download_dir, now(), auto_dir],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Every pending magnet as `(id, uri, download_dir, auto_dir)`, oldest first.
    pub fn list_magnets(&self) -> Result<Vec<(i64, String, String, bool)>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, uri, download_dir, auto_dir FROM magnet ORDER BY id")?;
        let rows =
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Change where a pending magnet's data will go (FR-8). The folder is now
    /// a chosen one, so a folder rule no longer replaces it.
    pub fn set_magnet_dir(&self, id: i64, download_dir: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE magnet SET download_dir = ?2, auto_dir = 0 WHERE id = ?1",
            params![id, download_dir],
        )?;
        Ok(())
    }

    /// Replace a pending magnet's tracker list, as [`Self::set_trackers`]
    /// does a torrent's. Its link is left as it came.
    pub fn set_magnet_trackers(&self, id: i64, trackers: &str) -> Result<(), StoreError> {
        let updated = self.conn.execute(
            "UPDATE magnet SET trackers = ?2 WHERE id = ?1",
            params![id, trackers],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(id));
        }
        Ok(())
    }

    /// A pending magnet's own tracker list; `None` when its link's stands.
    pub fn magnet_trackers(&self, id: i64) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row("SELECT trackers FROM magnet WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or(StoreError::NotFound(id))
    }

    /// Forget a pending magnet: it resolved into a torrent, or was removed.
    pub fn remove_magnet(&self, id: i64) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM magnet WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---- settings -------------------------------------------------------

    /// Each plugin's saved on/off switch, read without opening the database
    /// for writing: the plugins are configured before the session opens it,
    /// and `--plugins` must not create or migrate it. A database that does
    /// not exist yet, or predates plugin settings, has none.
    pub fn plugin_switches(path: &Path) -> Result<Vec<(String, bool)>, StoreError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'plugin_setting')",
            [],
            |r| r.get(0),
        )?;
        if !table {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare("SELECT plugin, value FROM plugin_setting WHERE key = 'host.enabled'")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)? == b"on")))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn plugin_setting(&self, plugin: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.conn.query_row("SELECT value FROM plugin_setting WHERE plugin=?1 AND key=?2",
            params![plugin, key], |r| r.get(0)).optional()?)
    }

    pub fn set_plugin_setting(&self, plugin: &str, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.conn.execute("INSERT INTO plugin_setting(plugin,key,value) VALUES (?1,?2,?3)
            ON CONFLICT(plugin,key) DO UPDATE SET value=excluded.value", params![plugin,key,value])?;
        Ok(())
    }

    pub fn set_setting(&self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let mut stmt = self.conn.prepare("SELECT value FROM setting WHERE key = ?1")?;
        let v: Option<Vec<u8>> = stmt
            .query_row(params![key], |r| r.get(0))
            .optional()?;
        Ok(v)
    }

    pub fn set_setting_str(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.set_setting(key, value.as_bytes())
    }

    pub fn setting_str(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .setting(key)?
            .and_then(|v| String::from_utf8(v).ok()))
    }

    pub fn set_setting_u64(&self, key: &str, value: u64) -> Result<(), StoreError> {
        self.set_setting(key, value.to_string().as_bytes())
    }

    pub fn setting_u64(&self, key: &str) -> Result<Option<u64>, StoreError> {
        Ok(self.setting_str(key)?.and_then(|s| s.parse().ok()))
    }
}

/// Pack v1 piece hashes (20 bytes each) into one blob.
fn hashes_to_blob(hashes: &[[u8; 20]]) -> Vec<u8> {
    hashes.iter().flatten().copied().collect()
}


fn blob_to_hashes20(blob: &[u8]) -> Vec<[u8; 20]> {
    let (chunks, _) = blob.as_chunks::<20>();
    chunks.to_vec()
}


fn compat_from_str(s: &str) -> Compat {
    match s {
        "v2" => Compat::V2,
        "hybrid" => Compat::Hybrid,
        "hybrid_unreconcilable" => Compat::HybridUnreconcilable,
        _ => Compat::V1,
    }
}

fn row_to_torrent(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredTorrent> {
    let info_hash_vec: Vec<u8> = r.get(1)?;
    let mut info_hash = [0u8; 20];
    if info_hash_vec.len() == 20 {
        info_hash.copy_from_slice(&info_hash_vec);
    }
    let info_hash_v2: Option<Vec<u8>> = r.get(2)?;
    let info_hash_v2 = info_hash_v2.and_then(|v| {
        if v.len() == 20 {
            let mut a = [0u8; 20];
            a.copy_from_slice(&v);
            Some(a)
        } else {
            None
        }
    });
    let v1_blob: Vec<u8> = r.get(10)?;
    let state: String = r.get(12)?;
    let priority: u8 = r.get(24)?;

    Ok(StoredTorrent {
        id: r.get(0)?,
        info_hash,
        info_hash_v2,
        compat: compat_from_str(&r.get::<_, String>(3)?),
        name: r.get(4)?,
        download_dir: r.get(5)?,
        metadata: r.get(6)?,
        piece_length: r.get::<_, i64>(7)? as u32,
        piece_count: r.get::<_, i64>(8)? as u32,
        total_length: r.get::<_, i64>(9)? as u64,
        v1_piece_hashes: blob_to_hashes20(&v1_blob),
        state: TorrentState::parse(&state).unwrap_or(TorrentState::Paused),
        reason: r.get(13)?,
        downloaded: r.get::<_, i64>(14)? as u64,
        uploaded: r.get::<_, i64>(15)? as u64,
        added_at: r.get(16)?,
        completed_at: r.get(17)?,
        ratio_limit: r.get(18)?,
        seeding_time_limit: r.get(19)?,
        seeded_secs: r.get::<_, i64>(25)?.max(0) as u64,
        dl_limit: r.get::<_, Option<i64>>(20)?.map(|v| v as u64),
        ul_limit: r.get::<_, Option<i64>>(21)?.map(|v| v as u64),
        trackers: r.get(26)?,
        is_private: r.get::<_, i32>(22)? != 0,
        clean_shutdown: r.get::<_, i32>(23)? != 0,
        priority: TorrentPriority::ALL.into_iter().find(|&level| level as u8 == priority)
            .unwrap_or_default(),
    })
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS torrent (
  id                 INTEGER PRIMARY KEY,
  info_hash          BLOB NOT NULL,
  info_hash_v2       BLOB,
  compat             TEXT NOT NULL,
  name               TEXT NOT NULL,
  source             TEXT NOT NULL,
  metadata           BLOB,
  total_length       INTEGER NOT NULL,
  piece_length       INTEGER NOT NULL,
  piece_count        INTEGER NOT NULL,
  v1_piece_hashes    BLOB,
  v2_piece_hashes    BLOB,
  download_dir       TEXT NOT NULL,
  added_at           INTEGER NOT NULL,
  completed_at       INTEGER,
  state              TEXT NOT NULL,
  reason             TEXT,
  downloaded         INTEGER NOT NULL DEFAULT 0,
  uploaded           INTEGER NOT NULL DEFAULT 0,
  ratio_limit        REAL,
  seeding_time_limit INTEGER,
  dl_limit           INTEGER,
  ul_limit           INTEGER,
  is_private         INTEGER NOT NULL DEFAULT 0,
  clean_shutdown     INTEGER NOT NULL DEFAULT 1,
  priority           INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN 0 AND 2),
  seeded_secs        INTEGER NOT NULL DEFAULT 0,
  trackers           TEXT
);
CREATE INDEX IF NOT EXISTS torrent_info_hash ON torrent (info_hash);

CREATE TABLE IF NOT EXISTS file (
  torrent_id  INTEGER NOT NULL REFERENCES torrent(id) ON DELETE CASCADE,
  idx         INTEGER NOT NULL,
  path        BLOB NOT NULL,
  length      INTEGER NOT NULL,
  offset      INTEGER NOT NULL,
  piece_start INTEGER NOT NULL,
  piece_end   INTEGER NOT NULL,
  PRIMARY KEY (torrent_id, idx)
);

CREATE TABLE IF NOT EXISTS piece (
  torrent_id INTEGER NOT NULL REFERENCES torrent(id) ON DELETE CASCADE,
  idx        INTEGER NOT NULL,
  present    INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (torrent_id, idx)
);

CREATE TABLE IF NOT EXISTS file_priority (
  torrent_id INTEGER NOT NULL,
  idx        INTEGER NOT NULL,
  priority   INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN 0 AND 3),
  PRIMARY KEY (torrent_id, idx),
  FOREIGN KEY (torrent_id, idx) REFERENCES file(torrent_id, idx) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS peer (
  id         INTEGER PRIMARY KEY,
  source     TEXT NOT NULL,
  torrent_id INTEGER REFERENCES torrent(id) ON DELETE CASCADE,
  addr       TEXT NOT NULL,
  peer_id    BLOB,
  flags      INTEGER NOT NULL DEFAULT 0,
  last_seen  INTEGER NOT NULL,
  UNIQUE (source, torrent_id, addr)
);
CREATE INDEX IF NOT EXISTS peer_addr ON peer (addr);

CREATE TABLE IF NOT EXISTS magnet (
  id           INTEGER PRIMARY KEY,
  uri          TEXT NOT NULL,
  download_dir TEXT NOT NULL,
  added_at     INTEGER NOT NULL,
  auto_dir     INTEGER NOT NULL DEFAULT 0,
  trackers     TEXT
);

CREATE TABLE IF NOT EXISTS plugin_setting (
    plugin TEXT NOT NULL, key TEXT NOT NULL, value BLOB NOT NULL,
    PRIMARY KEY (plugin, key)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS setting (
  key   TEXT PRIMARY KEY,
  value BLOB
);
"#;
