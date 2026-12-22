//! Piece storage on disk (FR-4, FR-7, FR-31, FR-32, NFR-15, NFR-16, NFR-27).
//!
//! Files are created lazily, only when a piece that touches them is about to
//! be written (FR-4), so a 4 GiB torrent costs nothing until it downloads.
//! A piece may span several files; a block is written to whichever files its
//! byte range covers. Writes go through a single file handle at a time so the
//! kernel sees sequential I/O (NFR-15), and in-flight piece buffers are
//! reservations against the block budget (NFR-6, NFR-7).
#![deny(unsafe_code)]

use underpass_budget::{Pool, Reservation};
use underpass_hash::{check_piece, PieceHashes, PieceVerdict, V2Piece};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

// The Win32 calls NFR-45 lists; nothing else in the crate is `unsafe`.
#[allow(unsafe_code)]
mod sys;

/// The default download folder suggested to the user (FR-5, FR-8): the
/// shell's Downloads folder, else `Downloads` in the profile, else here.
pub fn default_download_dir() -> String {
    if let Some(downloads) = sys::downloads_folder() {
        return downloads;
    }
    std::env::var_os("USERPROFILE")
        .map(|p| std::path::PathBuf::from(p).join("Downloads").display().to_string())
        .unwrap_or_else(|| ".".to_string())
}
pub mod worker;
pub use worker::{DiskClient, DiskWorker, ManualDisk, PieceJob, PieceResult, ReadJob, Wake};

#[derive(Debug, thiserror::Error)]
pub enum DiskError {
    #[error("i/o error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("piece {0} is out of range for this torrent")]
    BadPiece(u32),
    #[error("block range {begin}..{end} is outside piece {piece} of {size} bytes")]
    BadRange {
        piece: u32,
        begin: u32,
        end: u32,
        size: u32,
    },
    #[error("block budget exhausted: {0} bytes requested")]
    BudgetExhausted(usize),
    #[error("torrent has no files")]
    NoFiles,
    #[error("path escapes the download directory: {0}")]
    UnsafePath(String),
    #[error("file already open: {0}")]
    AlreadyOpen(String),
    #[error("download folder is missing: {0}")]
    MissingFolder(String),
    #[error("file is missing: {0}")]
    MissingFile(String),
    #[error("file was truncated: {0}")]
    Truncated(String),
    /// The volume is full (FR-63). The text starts with "disk full", which is
    /// the reason the torrent shows (FR-14).
    #[error("disk full: cannot write {0}")]
    DiskFull(String),
}

/// A failed write: "disk full" when the volume ran out of space, otherwise
/// the I/O error as it came.
fn classify_write(path: &Path, source: std::io::Error) -> DiskError {
    // ERROR_HANDLE_DISK_FULL (39) and ERROR_DISK_FULL (112).
    let full = source.kind() == ErrorKind::StorageFull
        || matches!(source.raw_os_error(), Some(39) | Some(112));
    if full {
        DiskError::DiskFull(path.display().to_string())
    } else {
        DiskError::Io {
            path: path.display().to_string(),
            source,
        }
    }
}

/// A failed read of a file that should already hold verified bytes.
fn classify_read(path: &Path, source: std::io::Error) -> DiskError {
    let shown = path.display().to_string();
    match source.kind() {
        ErrorKind::NotFound => DiskError::MissingFile(shown),
        ErrorKind::UnexpectedEof => DiskError::Truncated(shown),
        _ => DiskError::Io { path: shown, source },
    }
}

/// Whether `relative` names something under the folder it is joined to:
/// one or more plain names, no `..`, `.`, root or drive.
fn stays_inside(relative: &Path) -> bool {
    relative.components().next().is_some()
        && relative.components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// One file inside a torrent, with the byte geometry the piece store needs.
#[derive(Debug, Clone)]
pub struct FileSpec {
    /// Path relative to the download root, already sanitised by the parser.
    pub relative: PathBuf,
    pub length: u64,
    /// Byte offset of this file within the concatenated torrent payload.
    pub offset: u64,
}

impl FileSpec {
    /// Inclusive byte range this file occupies in the payload.
    pub fn end(&self) -> u64 {
        self.offset + self.length
    }

    /// True if the file intersects the payload range `start..end`.
    pub fn intersects(&self, start: u64, end: u64) -> bool {
        self.length != 0 && self.offset < end && start < self.end()
    }
}

/// Geometry for one torrent, built once and shared by the store.
#[derive(Debug, Clone)]
pub struct Geometry {
    pub piece_length: u32,
    pub piece_count: u32,
    pub total_length: u64,
    files: Vec<FileSpec>,
    /// Pieces end at their file's end (a v2-only torrent, BEP 52), rather
    /// than running on into the next file.
    aligned: bool,
}

impl Geometry {
    pub fn new(piece_length: u32, total_length: u64, files: Vec<FileSpec>) -> Self {
        let piece_count = total_length.div_ceil(u64::from(piece_length)) as u32;
        Self {
            piece_length,
            piece_count,
            total_length,
            files,
            aligned: false,
        }
    }

    /// The layout of a v2-only torrent: every file starts on a piece and its
    /// last piece ends with it, so no piece spans two files.
    pub fn aligned(mut self) -> Self {
        self.aligned = true;
        self
    }

    pub fn is_aligned(&self) -> bool {
        self.aligned
    }

    pub fn files(&self) -> &[FileSpec] {
        &self.files
    }

    /// Byte length of piece `index`; the last piece may be shorter, and in
    /// an aligned layout the last piece of every file.
    pub fn piece_size(&self, index: u32) -> u32 {
        if self.aligned {
            let start = u64::from(index) * u64::from(self.piece_length);
            return self
                .files_in(start, start + 1)
                .next()
                .map_or(0, |(_, f)| (f.end() - start).min(u64::from(self.piece_length)) as u32);
        }
        if index + 1 >= self.piece_count {
            let start = u64::from(index) * u64::from(self.piece_length);
            (self.total_length - start).min(u64::from(self.piece_length)) as u32
        } else {
            self.piece_length
        }
    }

    /// The payload byte range covered by piece `index`.
    pub fn piece_range(&self, index: u32) -> (u64, u64) {
        let start = u64::from(index) * u64::from(self.piece_length);
        let end = start + u64::from(self.piece_size(index));
        (start, end)
    }

    /// Indices of the files a piece touches, ascending. Returns an empty
    /// vector for a piece past the end of the torrent.
    pub fn files_for_piece(&self, index: u32) -> Vec<usize> {
        let (start, end) = self.piece_range(index);
        self.files_in(start, end).map(|(i, _)| i).collect()
    }

    /// The files the payload range `start..end` touches, ascending.
    ///
    /// Files are laid out in offset order, so the first one is found by
    /// binary search. Scanning every file instead cost a pass over the whole
    /// file list per 16 KiB block, which for a torrent of thousands of files
    /// was most of the work of writing or serving a block.
    fn files_in(&self, start: u64, end: u64) -> impl Iterator<Item = (usize, &FileSpec)> {
        let first = self.files.partition_point(|f| f.end() <= start);
        self.files[first..]
            .iter()
            .enumerate()
            .map(move |(i, f)| (first + i, f))
            .take_while(move |(_, f)| f.offset < end)
            .filter(move |(_, f)| f.intersects(start, end))
    }
}

/// The most files one torrent keeps open at once.
///
/// Handles were kept for the torrent's whole life, so a torrent of thousands
/// of files held thousands of handles, each with its kernel and CRT state.
/// Past this many the least recently used one is closed; reopening a file is
/// cheap next to the write that needs it.
pub const MAX_OPEN_FILES: usize = 16;

/// Open handles by file index, with a use stamp for eviction.
#[derive(Default)]
struct Handles {
    open: HashMap<usize, (File, u64)>,
    clock: u64,
}

impl Handles {
    fn touch(&mut self, file_index: usize) -> Option<&mut File> {
        self.clock += 1;
        let now = self.clock;
        self.open.get_mut(&file_index).map(|(f, used)| {
            *used = now;
            f
        })
    }

    fn insert(&mut self, file_index: usize, file: File) {
        while self.open.len() >= MAX_OPEN_FILES {
            let oldest = self
                .open
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(i, _)| *i);
            match oldest.and_then(|i| self.open.remove(&i)) {
                Some((mut f, _)) => {
                    let _ = f.flush();
                }
                None => break,
            }
        }
        self.clock += 1;
        self.open.insert(file_index, (file, self.clock));
    }
}

/// The set of files for one torrent, with lazily created handles.
///
/// Handles are opened on first use and kept, so repeated piece writes do not
/// reopen files (NFR-15), but at most [`MAX_OPEN_FILES`] at a time.
pub struct PieceStore {
    root: PathBuf,
    geometry: Geometry,
    files: std::sync::Mutex<Handles>,
    priorities: std::sync::Arc<[underpass_core::FilePriority]>,
    boundary_cache: Option<PathBuf>,
    /// Where the next incremental file check starts. A large torrent is
    /// stated a few files at a time so one tick does not walk every path.
    probe_at: AtomicUsize,
    /// Files written since the last [`sync_dirty`](Self::sync_dirty), whose
    /// data may still be only in the OS cache.
    dirty: std::sync::Mutex<std::collections::BTreeSet<usize>>,
}

impl PieceStore {
    /// Create a store rooted at `root`. The directory is created eagerly, but
    /// no torrent file is created until a piece needs it (FR-4).
    pub fn new(root: PathBuf, geometry: Geometry) -> Result<Self, DiskError> {
        if geometry.files.is_empty() {
            return Err(DiskError::NoFiles);
        }
        if let Some(bad) = geometry.files.iter().find(|f| !stays_inside(&f.relative)) {
            return Err(DiskError::UnsafePath(bad.relative.display().to_string()));
        }
        std::fs::create_dir_all(&root).map_err(|e| DiskError::Io {
            path: root.display().to_string(),
            source: e,
        })?;
        Ok(Self {
            root,
            geometry,
            files: std::sync::Mutex::new(Handles::default()),
            priorities: Default::default(),
            boundary_cache: None,
            probe_at: AtomicUsize::new(0),
            dirty: Default::default(),
        })
    }

    /// The download folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Bytes the user may still write on the volume holding the download
    /// folder, or `None` when that cannot be read (FR-63).
    pub fn free_space(&self) -> Option<u64> {
        let mut at = self.root.as_path();
        loop {
            if at.exists() {
                return crate::sys::free_space(at);
            }
            at = at.parent()?;
        }
    }

    /// Make every write since the last call durable: `sync_data` on each file
    /// written, so a piece reported durable survives a power cut (NFR-21).
    ///
    /// A file whose handle was closed in the meantime is reopened for the
    /// sync: Windows caches a file's data per file, not per handle, so any
    /// handle with write access flushes it. A file that is gone has nothing
    /// left to flush and is skipped. On failure the files not yet synced stay
    /// dirty for the next call.
    pub fn sync_dirty(&self) -> Result<(), DiskError> {
        let dirty: Vec<usize> = {
            let mut set = self.dirty.lock().expect("piece store dirty set poisoned");
            std::mem::take(&mut *set).into_iter().collect()
        };
        for (n, &file_index) in dirty.iter().enumerate() {
            let path = self.path_of(file_index)?;
            let synced = {
                let mut map = self.files.lock().expect("piece store file map poisoned");
                match map.touch(file_index) {
                    Some(file) => file.sync_data(),
                    None => {
                        drop(map);
                        match OpenOptions::new().write(true).open(&path) {
                            Ok(file) => file.sync_data(),
                            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                            Err(e) => Err(e),
                        }
                    }
                }
            };
            if let Err(e) = synced {
                self.dirty
                    .lock()
                    .expect("piece store dirty set poisoned")
                    .extend(dirty[n..].iter().copied());
                return Err(classify_write(&path, e));
            }
        }
        Ok(())
    }

    /// How many files hold writes not yet made durable.
    pub fn dirty_files(&self) -> usize {
        self.dirty.lock().map(|d| d.len()).unwrap_or(0)
    }

    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    pub fn with_priorities(
        mut self,
        priorities: std::sync::Arc<[underpass_core::FilePriority]>,
        boundary_cache: PathBuf,
    ) -> Self {
        self.priorities = priorities;
        self.boundary_cache = Some(boundary_cache);
        self
    }

    pub fn priorities(&self) -> &std::sync::Arc<[underpass_core::FilePriority]> {
        &self.priorities
    }

    pub fn at_root(&self, root: PathBuf) -> Result<Self, DiskError> {
        let mut store = Self::new(root, self.geometry.clone())?;
        store.priorities = self.priorities.clone();
        store.boundary_cache = self.boundary_cache.clone();
        Ok(store)
    }

    pub fn create_selected_empty_files(&self) -> Result<(), DiskError> {
        let mut handles = self.files.lock().expect("piece store file map poisoned");
        for (index, file) in self.geometry.files().iter().enumerate() {
            if file.length == 0 && self.wanted(index) {
                Self::open_into(&mut handles, index, self.path_of(index)?)?;
            }
        }
        Ok(())
    }

    fn wanted(&self, file: usize) -> bool {
        self.priorities.get(file).copied().unwrap_or_default().wanted()
    }

    fn boundary_path(&self, piece: u32) -> Option<PathBuf> {
        self.boundary_cache.as_ref().map(|dir| dir.join(format!("{piece}.piece")))
    }

    /// A verified piece can straddle files excluded from the download. Keep
    /// the boundary piece in the session cache so it can still be hashed and
    /// uploaded while selected bytes are also written to their normal paths.
    fn write_verified_piece(&self, piece: u32, data: &[u8]) -> Result<(), DiskError> {
        let (start, end) = self.geometry.piece_range(piece);
        if self.geometry.files_in(start, end).any(|(i, _)| !self.wanted(i)) {
            if let Some(path) = self.boundary_path(piece) {
                std::fs::create_dir_all(path.parent().expect("cache directory"))
                    .and_then(|()| std::fs::write(&path, data))
                    .map_err(|source| DiskError::Io { path: path.display().to_string(), source })?;
            }
        }
        self.write_block(piece, 0, data)
    }

    fn path_of(&self, file_index: usize) -> Result<PathBuf, DiskError> {
        let rel = &self
            .geometry
            .files
            .get(file_index)
            .ok_or(DiskError::BadPiece(file_index as u32))?
            .relative;
        // The parser already sanitised every component, but the path is
        // checked here too, so a bug in the parser cannot escape the root.
        // `starts_with` alone is not enough: it compares components without
        // resolving them, so `root\..\x` passes it.
        let full = self.root.join(rel);
        if !stays_inside(rel) || !full.starts_with(&self.root) {
            return Err(DiskError::UnsafePath(full.display().to_string()));
        }
        Ok(full)
    }

    /// Open (and create, with its parent directories) the handle for a file.
    fn open_into(
        map: &mut Handles,
        file_index: usize,
        path: PathBuf,
    ) -> Result<(), DiskError> {
        if map.open.contains_key(&file_index) {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| DiskError::Io {
                path: parent.display().to_string(),
                source: e,
            })?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| classify_write(&path, e))?;
        // A new (empty) file is made sparse before its first write, so a
        // first write near the end of a large file does not zero-fill what
        // comes before it (FR-63). An existing file keeps what it is.
        if file.metadata().map(|m| m.len() == 0).unwrap_or(false) {
            let _ = crate::sys::set_sparse(&file);
        }
        map.insert(file_index, file);
        Ok(())
    }

    /// Write `data` as part of piece `piece`, starting at byte `begin` within
    /// that piece. The data may span file boundaries; it is split across the
    /// files the piece touches.
    pub fn write_block(
        &self,
        piece: u32,
        begin: u32,
        data: &[u8],
    ) -> Result<(), DiskError> {
        let piece_size = self.geometry.piece_size(piece);
        let block_start = u64::from(begin);
        let block_end = block_start + data.len() as u64;
        if block_end > u64::from(piece_size) {
            return Err(DiskError::BadRange {
                piece,
                begin,
                end: block_end as u32,
                size: piece_size,
            });
        }

        // Absolute payload coordinates of this block.
        let piece_start = u64::from(piece) * u64::from(self.geometry.piece_length);
        let abs_start = piece_start + block_start;
        let abs_end = abs_start + data.len() as u64;

        let mut map = self.files.lock().expect("piece store file map poisoned");
        for (file_index, spec) in self.geometry.files_in(abs_start, abs_end) {
            if !self.wanted(file_index) {
                continue;
            }
            // The slice of the block that lands in this file.
            let file_start = abs_start.max(spec.offset);
            let file_end = abs_end.min(spec.end());
            let skip = (file_start - abs_start) as usize;
            let take = (file_end - file_start) as usize;
            let chunk = &data[skip..skip + take];

            // Open the handle if this is the file's first write.
            let path = self.path_of(file_index)?;
            Self::open_into(&mut map, file_index, path.clone())?;
            let write_at = file_start - spec.offset;
            let wrote = {
                let file = map.touch(file_index).expect("just opened");
                file.seek(SeekFrom::Start(write_at))
                    .and_then(|_| file.write_all(chunk))
            };
            // A rejected write (disk full, a read-only file, a handle whose
            // file has gone) must not be retried on the same handle.
            if let Err(e) = wrote {
                map.open.remove(&file_index);
                return Err(classify_write(&path, e));
            }
            self.dirty
                .lock()
                .expect("piece store dirty set poisoned")
                .insert(file_index);
        }
        Ok(())
    }

    /// Read piece `piece` back from disk, for verification (FR-7, NFR-27).
    /// Returns the concatenated piece bytes.
    pub fn read_piece(&self, piece: u32) -> Result<Vec<u8>, DiskError> {
        let size = self.geometry.piece_size(piece);
        self.read_span(piece, 0, size)
    }

    /// Read `length` bytes of piece `piece` starting at `begin` (FR-15).
    ///
    /// This is the upload path: serving one 16 KiB block must not read and copy
    /// the whole piece, which for a multi-megabyte piece would dominate seeding
    /// (FR-16, NFR-13). A missing file is zero-filled so a re-verify can flag
    /// that one piece (FR-32). Uploads use [`read_span_required`] instead, so
    /// a deleted file is never served as zeros.
    pub fn read_span(&self, piece: u32, begin: u32, length: u32) -> Result<Vec<u8>, DiskError> {
        self.read_span_mode(piece, begin, length, false)
    }

    /// Like [`read_span`], but a missing or short file is an error.
    ///
    /// The file is not created. A caller that still believes the piece is
    /// held must stop rather than upload a hole.
    pub fn read_span_required(
        &self,
        piece: u32,
        begin: u32,
        length: u32,
    ) -> Result<Vec<u8>, DiskError> {
        self.read_span_mode(piece, begin, length, true)
    }

    fn read_span_mode(
        &self,
        piece: u32,
        begin: u32,
        length: u32,
        required: bool,
    ) -> Result<Vec<u8>, DiskError> {
        let piece_size = self.geometry.piece_size(piece);
        if begin >= piece_size {
            return Ok(Vec::new());
        }
        let length = length.min(piece_size - begin);
        let (piece_start, _) = self.geometry.piece_range(piece);
        let span_start = piece_start + begin as u64;
        let span_end = span_start + length as u64;
        let mut out = Vec::with_capacity(length as usize);
        let mut cached_boundary = None;
        // Where the bytes read so far end. A gap between files is a hybrid
        // torrent's BEP 47 pad file, which is never stored: it reads as zeros.
        let mut cursor = span_start;

        let mut map = self.files.lock().expect("piece store file map poisoned");
        for (file_index, spec) in self.geometry.files_in(span_start, span_end) {
            // The portion of this span stored in this file.
            let read_start = span_start.max(spec.offset);
            let read_end = span_end.min(spec.end());
            if read_end <= read_start {
                continue;
            }
            if read_start > cursor {
                out.resize(out.len() + (read_start - cursor) as usize, 0);
            }
            cursor = read_end;
            let read_at = read_start - spec.offset;
            let len = (read_end - read_start) as usize;

            if !self.wanted(file_index) {
                let cached = cached_boundary.get_or_insert_with(|| {
                    self.boundary_path(piece).and_then(|path| File::open(path).ok())
                });
                if let Some(file) = cached {
                    let before = out.len();
                    out.resize(before + len, 0);
                    if file.seek(SeekFrom::Start(read_start - piece_start))
                        .and_then(|_| file.read_exact(&mut out[before..])).is_ok()
                    {
                        continue;
                    }
                    out.truncate(before);
                }
                // Previously selected files may already exist at their original paths.
            }

            let path = self.path_of(file_index)?;
            // A store created after a restart has no open handles, so open the
            // file for reading if it exists. Without this the resume path
            // (FR-31) would read every piece back as zeros. Creating it here
            // would replace a file the user deleted.
            if !map.open.contains_key(&file_index) && path.exists() {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|e| DiskError::Io {
                        path: path.display().to_string(),
                        source: e,
                    })?;
                map.insert(file_index, file);
            }

            if map.touch(file_index).is_none() {
                if required {
                    return Err(DiskError::MissingFile(path.display().to_string()));
                }
                // The file does not exist: this span was never written.
                // Append zeros so the caller sees a short span that fails its
                // hash check.
                out.resize(out.len() + len, 0);
                continue;
            }
            // A short read means the file was truncated or the region is
            // sparse. Either way the piece is not intact, so zero-fill the
            // remainder: the hash check will then fail and flag the piece
            // (FR-32, NFR-27). Surfacing the read error instead would abort a
            // re-verify over a single damaged piece. An upload cannot do that:
            // the missing bytes would be sent as if they were the piece.
            let result = {
                let file = map.touch(file_index).expect("just checked");
                if required {
                    let before = out.len();
                    out.resize(before + len, 0);
                    let read = file
                        .seek(SeekFrom::Start(read_at))
                        .and_then(|_| file.read_exact(&mut out[before..]));
                    if read.is_err() {
                        out.truncate(before);
                    }
                    read
                } else {
                    file.seek(SeekFrom::Start(read_at)).map(|_| {
                        let before = out.len();
                        out.resize(before + len, 0);
                        // A short or failed read leaves the tail zero. The hash
                        // check then fails and flags that piece, instead of
                        // aborting the whole re-verify.
                        let _ = file.read(&mut out[before..]);
                    })
                }
            };
            if let Err(e) = result {
                map.open.remove(&file_index);
                return Err(if required {
                    classify_read(&path, e)
                } else {
                    DiskError::Io {
                        path: path.display().to_string(),
                        source: e,
                    }
                });
            }
        }
        // A pad file at the end of the span leaves a gap there too.
        out.resize(length as usize, 0);
        Ok(out)
    }

    /// Refuse to write `piece` when a file it shares already holds verified
    /// bytes and that file is gone or short.
    ///
    /// The first write of a file that holds nothing yet may still create it
    /// (FR-4). This check does not create anything: opening with `create`
    /// would replace a deleted file and wipe the pieces still marked held.
    pub fn missing_verified(
        &self,
        piece: u32,
        has_any: bool,
        has_piece: impl Fn(u32) -> bool,
    ) -> Result<(), DiskError> {
        let needs = self.verified_needs(piece, has_any, has_piece)?;
        self.check_verified(&needs)
    }

    /// What [`missing_verified`](Self::missing_verified) checks, worked out
    /// without touching the disk: `None` when nothing is held yet, otherwise
    /// each file `piece` shares that already holds verified bytes, with how
    /// long it must be. The engine works this out from its have-set and the
    /// disk worker checks it, so the have-set does not cross threads.
    pub fn verified_needs(
        &self,
        piece: u32,
        has_any: bool,
        has_piece: impl Fn(u32) -> bool,
    ) -> Result<Option<Vec<(usize, u64)>>, DiskError> {
        if !has_any {
            return Ok(None);
        }
        if piece >= self.geometry.piece_count {
            return Err(DiskError::BadPiece(piece));
        }
        let (start, end) = self.geometry.piece_range(piece);
        let mut needs = Vec::new();
        for (file_index, spec) in self.geometry.files_in(start, end) {
            if !self.wanted(file_index) {
                continue;
            }
            let need = self.verified_end(spec.offset, spec.length, &has_piece);
            if need > 0 {
                needs.push((file_index, need));
            }
        }
        Ok(Some(needs))
    }

    /// Check what [`verified_needs`](Self::verified_needs) listed: the folder
    /// exists, and each file is there and long enough.
    pub fn check_verified(&self, needs: &Option<Vec<(usize, u64)>>) -> Result<(), DiskError> {
        let Some(needs) = needs else {
            return Ok(());
        };
        self.require_folder()?;
        for &(file_index, need) in needs {
            self.require_file(&self.path_of(file_index)?, need)?;
        }
        Ok(())
    }

    /// Check up to `batch` files that already hold verified bytes.
    ///
    /// `from_start` begins at the first file. Otherwise the scan continues
    /// from the previous call, and a torrent smaller than `batch` is covered
    /// every call. Files that hold no verified bytes are skipped, so a
    /// download that has not created them yet is left alone (FR-4).
    pub fn probe_have(
        &self,
        has_any: bool,
        has_piece: impl Fn(u32) -> bool,
        batch: usize,
        from_start: bool,
    ) -> Result<(), DiskError> {
        if !has_any {
            return Ok(());
        }
        self.require_folder()?;
        let n = self.geometry.files().len();
        if n == 0 {
            return Ok(());
        }
        let mut cursor = if from_start {
            0
        } else {
            self.probe_at.load(Ordering::Relaxed) % n
        };
        let mut checked = 0usize;
        let mut scanned = 0usize;
        while scanned < n && checked < batch {
            let file_index = cursor;
            cursor = (cursor + 1) % n;
            scanned += 1;
            if !self.wanted(file_index) {
                continue;
            }
            let (offset, length) = {
                let spec = &self.geometry.files()[file_index];
                (spec.offset, spec.length)
            };
            let need = self.verified_end(offset, length, &has_piece);
            if need == 0 {
                continue;
            }
            checked += 1;
            self.require_file(&self.path_of(file_index)?, need)?;
        }
        self.probe_at.store(cursor, Ordering::Relaxed);
        Ok(())
    }

    /// How far into a file the held pieces reach, or 0 when none of it is held.
    ///
    /// The highest held piece decides: a later piece always ends at least as
    /// far into the file as an earlier one. Seeding then returns on the first
    /// look instead of walking every piece.
    fn verified_end(&self, offset: u64, length: u64, has_piece: &impl Fn(u32) -> bool) -> u64 {
        if length == 0 {
            return 0;
        }
        let piece_len = u64::from(self.geometry.piece_length.max(1));
        let first = offset / piece_len;
        let last = (offset + length - 1) / piece_len;
        let limit = u64::from(self.geometry.piece_count);
        if limit == 0 || first >= limit {
            return 0;
        }
        let last = last.min(limit - 1);
        if first > last {
            return 0;
        }
        for piece in (first..=last).rev() {
            if !has_piece(piece as u32) {
                continue;
            }
            let (_, pe) = self.geometry.piece_range(piece as u32);
            return pe.min(offset + length).saturating_sub(offset);
        }
        0
    }

    fn require_folder(&self) -> Result<(), DiskError> {
        let path = self.root.display().to_string();
        match std::fs::metadata(&self.root) {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(DiskError::Io {
                path,
                source: std::io::Error::other("download folder is not a directory"),
            }),
            Err(source) if source.kind() == ErrorKind::NotFound => Err(DiskError::MissingFolder(path)),
            Err(source) => Err(DiskError::Io { path, source }),
        }
    }

    fn require_file(&self, path: &Path, need: u64) -> Result<(), DiskError> {
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() >= need => Ok(()),
            Ok(_) => Err(DiskError::Truncated(path.display().to_string())),
            Err(source) if source.kind() == ErrorKind::NotFound => {
                Err(DiskError::MissingFile(path.display().to_string()))
            }
            Err(source) => Err(DiskError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Close all open handles, flushing buffers to disk. Called on pause and
    /// shutdown so a checkpoint reflects the data on disk (NFR-29).
    pub fn close_all(&self) {
        let mut map = self.files.lock().expect("piece store file map poisoned");
        for (file, _) in map.open.values_mut() {
            let _ = file.flush();
        }
        map.open.clear();
    }

    /// How many files this store holds open now.
    pub fn open_files(&self) -> usize {
        self.files.lock().map(|m| m.open.len()).unwrap_or(0)
    }
}

/// A piece under construction: blocks arrive in any order, then the finished
/// piece is verified and written. The buffer is a budget reservation, so a
/// torrent with more pieces in flight than the budget allows is refused rather
/// than growing the process (NFR-6, NFR-7).
pub struct PieceAssembler {
    /// This piece's real size; the last piece may be short.
    piece_size: u32,
    piece: u32,
    buffer: Vec<u8>,
    /// Which byte ranges of the piece have been written, as a simple presence
    /// bitmap over blocks.
    block_size: u32,
    block_present: Vec<bool>,
    /// Held for the assembler's lifetime to keep the bytes counted against
    /// the block budget. Dropping the assembler releases it (NFR-6, NFR-7).
    _reservation: Option<Reservation>,
}

impl PieceAssembler {
    /// Begin assembling piece `piece` against the process-wide budget. When
    /// the block pool is exhausted this returns `Err` so the caller defers the
    /// piece (NFR-7, AC-5).
    pub fn begin(
        geometry: &Geometry,
        piece: u32,
        block_size: u32,
    ) -> Result<Self, DiskError> {
        Self::begin_with(underpass_budget::current(), geometry, piece, block_size)
    }

    /// Begin assembling piece `piece` drawing on an explicit budget.
    ///
    /// Production code uses [`PieceAssembler::begin`]. This entry point exists
    /// so a test can assert reservation behaviour against an isolated
    /// accountant, where sibling tests running in parallel in the same
    /// process cannot perturb the counters.
    pub fn begin_with(
        budget: &'static underpass_budget::Budget,
        geometry: &Geometry,
        piece: u32,
        block_size: u32,
    ) -> Result<Self, DiskError> {
        if piece >= geometry.piece_count {
            return Err(DiskError::BadPiece(piece));
        }
        let size = geometry.piece_size(piece) as usize;
        let reservation = budget
            .try_reserve(Pool::Blocks, size)
            .ok_or(DiskError::BudgetExhausted(size))?;
        let block_size = block_size.max(1);
        let blocks = (size as u32).div_ceil(block_size) as usize;
        Ok(Self {
            piece_size: size as u32,
            piece,
            buffer: take_buffer(size),
            block_size,
            block_present: vec![false; blocks],
            _reservation: Some(reservation),
        })
    }

    pub fn piece(&self) -> u32 {
        self.piece
    }

    /// True when every block of the piece has arrived.
    pub fn is_complete(&self) -> bool {
        self.block_present.iter().all(|b| *b)
    }

    /// Bytes still outstanding.
    pub fn missing(&self) -> usize {
        self.block_present.iter().filter(|b| !**b).count()
    }

    /// Copy a block into the piece buffer.
    ///
    /// A block must be exactly `block_size` bytes, except for the final block
    /// of the piece, which is short. A short block anywhere else is a protocol
    /// violation: accepting one would leave zeros in the middle of the piece
    /// and produce a piece that can never verify (NFR-25).
    ///
    /// Duplicate blocks are accepted, which happens naturally in the endgame
    /// phase.
    pub fn add_block(&mut self, begin: u32, data: &[u8]) -> Result<(), DiskError> {
        let piece_size = self.piece_size;
        let end = u64::from(begin) + data.len() as u64;
        if end > u64::from(piece_size) || begin >= piece_size {
            return Err(DiskError::BadRange {
                piece: self.piece,
                begin,
                end: end as u32,
                size: piece_size,
            });
        }
        let is_final_block = end == u64::from(piece_size);
        if data.len() as u32 != self.block_size && !is_final_block {
            return Err(DiskError::BadRange {
                piece: self.piece,
                begin,
                end: end as u32,
                size: piece_size,
            });
        }

        let begin = begin as usize;
        self.buffer[begin..begin + data.len()].copy_from_slice(data);
        let first_block = (begin as u32) / self.block_size;
        let last_block = ((begin + data.len() - 1) as u32) / self.block_size;
        for b in first_block..=last_block {
            if let Some(slot) = self.block_present.get_mut(b as usize) {
                *slot = true;
            }
        }
        Ok(())
    }

    /// The assembled bytes, once complete.
    /// The size of the blocks it was built from; the last may be shorter.
    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    /// The SHA-1 of each block, in order, to tell which sender's block
    /// differed when a piece fails and a copy of it later passes.
    pub fn block_hashes(&self) -> Vec<[u8; 20]> {
        self.buffer.chunks(self.block_size.max(1) as usize).map(underpass_hash::hash_piece_v1).collect()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buffer
    }

    /// Verify the assembled piece against its v1 hash (FR-7, NFR-23). On
    /// success the caller writes the bytes to the store.
    pub fn verify(&self, v1_hash: Option<&[u8; 20]>) -> PieceVerdict {
        self.verify_both(0, v1_hash, None)
    }

    /// Verify the piece against its v1 hash, its v2 hash (BEP 52), or both.
    pub fn verify_both(&self, piece_length: u32, v1: Option<&[u8; 20]>, v2: Option<&V2Piece>) -> PieceVerdict {
        check_piece(piece_length, &self.buffer, v1, v2)
    }

    /// Write the verified piece to disk. Must be called only after `verify`
    /// returns `Valid`; a piece that failed its hash is discarded so it can be
    /// re-requested (NFR-23).
    pub fn commit(self, store: &PieceStore) -> Result<(), DiskError> {
        store.write_verified_piece(self.piece, &self.buffer)
    }
}

impl Drop for PieceAssembler {
    fn drop(&mut self) {
        give_buffer(std::mem::take(&mut self.buffer));
    }
}

/// How many spare piece buffers are kept for reuse (NFR-11).
const SPARE_BUFFERS: usize = 8;
/// The most bytes the spares may hold between them.
const SPARE_BYTES: usize = 16 * 1024 * 1024;

/// Finished pieces' buffers, kept for the next piece (NFR-11).
///
/// A download opens and closes a piece buffer for every piece, so without
/// reuse each one is a fresh large allocation whose pages are faulted in
/// again. The spares are few and capped in bytes, and
/// [`release_spare_buffers`] drops them all once nothing is downloading
/// (NFR-5).
static SPARES: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());

/// A zeroed buffer of `size` bytes, reusing a spare when one is big enough.
fn take_buffer(size: usize) -> Vec<u8> {
    let reused = SPARES.lock().ok().and_then(|mut spares| {
        let at = spares.iter().position(|b| b.capacity() >= size)?;
        Some(spares.swap_remove(at))
    });
    match reused {
        Some(mut buf) => {
            buf.clear();
            buf.resize(size, 0);
            buf
        }
        None => vec![0u8; size],
    }
}

/// Keep a finished piece's buffer for reuse, if there is room for it.
fn give_buffer(buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    if let Ok(mut spares) = SPARES.lock() {
        let held: usize = spares.iter().map(Vec::capacity).sum();
        if spares.len() < SPARE_BUFFERS && held + buf.capacity() <= SPARE_BYTES {
            spares.push(buf);
        }
    }
}

/// Free every spare piece buffer, for when the client goes idle (NFR-5).
/// Returns the bytes released.
pub fn release_spare_buffers() -> usize {
    match SPARES.lock() {
        Ok(mut spares) => {
            let bytes = spares.iter().map(Vec::capacity).sum();
            spares.clear();
            spares.shrink_to_fit();
            bytes
        }
        Err(_) => 0,
    }
}

/// Bytes held in spare piece buffers now.
pub fn spare_buffer_bytes() -> usize {
    SPARES
        .lock()
        .map(|s| s.iter().map(Vec::capacity).sum())
        .unwrap_or(0)
}

/// Re-verify a torrent's data against its recorded piece presence, repairing
/// sparse files by zero-filling any missing piece and marking it for
/// re-download (FR-32, NFR-27).
///
/// Returns the indices of pieces that failed verification.
pub fn reverify(
    store: &PieceStore,
    presence: &[bool],
    hashes: &PieceHashes,
) -> Result<Vec<u32>, DiskError> {
    let mut bad = Vec::new();
    for piece in 0..store.geometry().piece_count {
        if !presence.get(piece as usize).copied().unwrap_or(false) {
            // Never verified before; nothing to repair on disk.
            continue;
        }
        let data = store.read_piece(piece)?;
        // A hybrid piece that matches only its v1 hash still holds the
        // data the download took (FR-3 flags the torrent, not the piece).
        if hashes.check(piece, &data) == PieceVerdict::Invalid {
            bad.push(piece);
        }
    }
    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_disk_full_codes_and_the_kind_are_disk_full() {
        let path = Path::new("x.bin");
        for e in [
            std::io::Error::from_raw_os_error(112),
            std::io::Error::from_raw_os_error(39),
            std::io::Error::from(ErrorKind::StorageFull),
        ] {
            assert!(matches!(classify_write(path, e), DiskError::DiskFull(_)));
        }
        let other = classify_write(path, std::io::Error::from_raw_os_error(5));
        assert!(matches!(other, DiskError::Io { .. }));
    }
}
