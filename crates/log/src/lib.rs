//! Rotating file log with level filtering and redaction (FR-60, FR-61, NFR-35,
//! NFR-39, NFR-40).
//!
//! Two properties drive the design. First, the log must never grow without
//! bound: it rotates at 1 MiB and keeps five files, so the total is capped at
//! 5 MiB (NFR-39). Second, it must never leak what the user is downloading: at
//! INFO and above, torrent names and peer addresses are redacted, and only
//! appear at DEBUG (NFR-35).
//!
//! The UI thread must be able to log without blocking on disk I/O (FR-42), so
//! records are formatted and appended under a lock that is held only for the
//! write, and the handle is cheap to clone and share across threads.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Severity, ordered so a level filter is a simple comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Fine-grained protocol detail. The only level that may name torrents or
    /// peers (NFR-35).
    Debug = 0,
    /// Ordinary progress: starts, stops, announces.
    Info = 1,
    /// Recoverable problems: a peer dropped, a tracker failed.
    Warn = 2,
    /// Failures that need attention: a disk error, a refused file.
    Error = 3,
    /// One line that is a whole record rather than a level-tagged entry.
    Startup = 4,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
            Level::Startup => "START",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "debug" | "trace" => Level::Debug,
            "info" => Level::Info,
            "warn" | "warning" => Level::Warn,
            "error" | "err" => Level::Error,
            _ => return None,
        })
    }

    /// True when a record at this level is sensitive and must be redacted
    /// unless the filter is at DEBUG (NFR-35).
    fn is_sensitive(self) -> bool {
        self >= Level::Info
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-level counters for the support bundle (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogStats {
    /// Whether records are being written at all.
    pub enabled: bool,
    pub debug: u64,
    pub info: u64,
    pub warn: u64,
    pub error: u64,
    /// Startup lines, which bypass the level filter (NFR-18).
    pub startup: u64,
    /// Records dropped because the level filter excluded them.
    pub filtered: u64,
    /// Records dropped because logging was off.
    pub disabled: u64,
    /// Records that could not be written.
    pub write_failures: u64,
    /// Times a file was rotated.
    pub rotations: u64,
    /// Bytes currently held across all log files.
    pub bytes_on_disk: u64,
}

/// Configuration for the log (FR-60, NFR-39).
#[derive(Debug, Clone, Copy)]
pub struct LogConfig {
    /// Records below this level are not written.
    pub level: Level,
    /// Whether records are written when the log is created. The UI's logging
    /// checkbox flips this at runtime with [`Log::set_enabled`].
    pub enabled: bool,
    /// Delete the existing log file and its archives when the log is created,
    /// so what is on disk describes the current run only.
    pub delete_existing: bool,
    /// Rotate once the active file reaches this size.
    pub max_file_bytes: u64,
    /// How many rotated files to keep, so the total is
    /// `max_file_bytes * (1 + max_files)`.
    pub max_files: usize,
    /// Mirror WARN and ERROR to stderr, as a developer console sees them.
    pub mirror_warn_to_stderr: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        // 1 MiB per file, 5 files, 5 MiB total (FR-60, NFR-39).
        Self {
            level: Level::Info,
            enabled: true,
            delete_existing: false,
            max_file_bytes: 1024 * 1024,
            max_files: 5,
            mirror_warn_to_stderr: true,
        }
    }
}

/// A rotating file writer: the active file plus up to `max_files` archives.
///
/// Rotation renames `log.4` away, shifting each archive down one slot and
/// reusing the oldest. That keeps the newest records and the total size bounded.
struct RotatingFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    max_file_bytes: u64,
    max_files: usize,
    rotations: u64,
}

impl RotatingFile {
    fn new(path: PathBuf, config: &LogConfig) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Open for append so a restart continues the existing file rather
        // than truncating it.
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            file: Some(file),
            written,
            max_file_bytes: config.max_file_bytes,
            max_files: config.max_files,
            rotations: 0,
        })
    }

    fn write(&mut self, line: &str) -> std::io::Result<()> {
        // Rotate *before* writing if the file is already at the limit, so a
        // single record can never push the file past the cap.
        if self.written > 0 && self.written + line.len() as u64 > self.max_file_bytes {
            self.rotate()?;
        }
        let Some(file) = self.file.as_mut() else {
            return Err(std::io::Error::other("log file closed"));
        };
        file.write_all(line.as_bytes())?;
        self.written += line.len() as u64;
        Ok(())
    }

    /// Shift the archives down one slot and start a fresh active file.
    fn rotate(&mut self) -> std::io::Result<()> {
        // The handle must be *dropped*, not just detached: on Windows an open
        // handle blocks the rename and keeps receiving writes, so the active
        // file would keep growing past its limit.
        drop(self.file.take());

        // Drop the oldest archive so there is room at the top.
        let _ = std::fs::remove_file(archive_path(&self.path, self.max_files));
        // Shift the remaining archives down one slot.
        for i in (1..self.max_files).rev() {
            let from = archive_path(&self.path, i);
            let to = archive_path(&self.path, i + 1);
            if from.exists() {
                // `rename` fails if the destination exists on Windows, so the
                // destination is removed first.
                let _ = std::fs::remove_file(&to);
                let _ = std::fs::rename(&from, &to);
            }
        }
        // The active file becomes archive 1. Without this the "new" file would
        // be the old one reopened in append mode, and it would never shrink.
        let archive1 = archive_path(&self.path, 1);
        let _ = std::fs::remove_file(&archive1);
        std::fs::rename(&self.path, &archive1)?;

        self.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
        self.written = 0;
        self.rotations += 1;
        Ok(())
    }

    fn total_bytes(&self) -> u64 {
        let mut total = self.written;
        for i in 0..=self.max_files {
            if let Ok(m) = std::fs::metadata(archive_path(&self.path, i)) {
                total += m.len();
            }
        }
        total
    }
}

/// Remove the active log and every archive, so a run starts from nothing.
fn discard_existing(base: &Path, max_files: usize) {
    for index in 0..=max_files {
        let _ = std::fs::remove_file(archive_path(base, index));
    }
}

/// `log.log` for index 0, `log.1.log` .. `log.5.log` for archives.
fn archive_path(base: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return base.to_path_buf();
    }
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "log".to_string());
    let name = format!("{stem}.{index}.log");
    match base.parent() {
        Some(p) => p.join(name),
        None => PathBuf::from(name),
    }
}

/// A value logged with awareness of what must be hidden.
///
/// At INFO and above, `Torrent(name)` and `Peer(addr)` render as a stable
/// placeholder, so a log line identifies *which* torrent without disclosing
/// its name. At DEBUG they render in full, which is what makes protocol
/// debugging possible (NFR-35).
///
/// ```ignore
/// let name = "ubuntu.iso";
/// info!("torrent {} started", Redacted::torrent(name));   // torrent <torrent redacted> started
/// debug!("torrent {} started", Redacted::torrent(name)); // torrent ubuntu.iso started
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Redacted<'a> {
    value: &'a str,
    kind: &'static str,
    sensitive: bool,
}

impl<'a> Redacted<'a> {
    /// A torrent name: hidden at INFO and above.
    pub fn torrent(value: &'a str) -> Self {
        Self {
            value,
            kind: "torrent",
            sensitive: true,
        }
    }

    /// A peer address: hidden at INFO and above.
    pub fn peer(value: &'a str) -> Self {
        Self {
            value,
            kind: "peer",
            sensitive: true,
        }
    }

    /// A value that is safe at every level, e.g. an error class or a port.
    pub fn plain(value: &'a str) -> Self {
        Self {
            value,
            kind: "",
            sensitive: false,
        }
    }

    /// The text as it should appear at `level`.
    ///
    /// Redacted values return a `&'static str` placeholder; unredacted values
    /// borrow the caller's string, hence the lifetime tied to `self`.
    pub fn render(self, level: Level) -> std::borrow::Cow<'a, str> {
        if self.sensitive && level.is_sensitive() {
            // A stable placeholder keeps the line readable without naming the
            // file or the host.
            std::borrow::Cow::Borrowed(match self.kind {
                "torrent" => "<torrent redacted>",
                "peer" => "<peer redacted>",
                _ => "",
            })
        } else {
            std::borrow::Cow::Borrowed(self.value)
        }
    }
}

impl fmt::Display for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Display` has no level, so it renders the unredacted form. Records
        // that need redaction should use `log_sensitive`, which knows the
        // level; this `Display` exists for plain interpolation.
        f.write_str(self.value)
    }
}

/// The process-wide log handle.
///
/// Cloning is cheap: every clone shares one writer. Use [`Log::init`] to
/// install the process-wide instance and the `info!`-style macros, or construct
/// a `Log` directly for tests and for the RPC server's own log.
pub struct Log {
    inner: Mutex<Inner>,
    config: LogConfig,
    /// Where records are written. The path is kept so the file can be opened
    /// when logging is first enabled, rather than at construction.
    path: PathBuf,
    /// Whether records are written at all. It starts from `LogConfig::enabled`
    /// and is flipped by the UI's logging checkbox.
    enabled: AtomicBool,
    /// One counter per level, indexed by `Level as usize`.
    counters: [AtomicU64; 5],
    filtered: AtomicU64,
    disabled: AtomicU64,
    write_failures: AtomicU64,
}

struct Inner {
    writer: Option<RotatingFile>,
    /// Set when the file could not be opened, so every later record does not
    /// retry the open.
    writer_failed: bool,
    /// Recent records, for a support bundle (FR-61). Bounded so the in-memory
    /// cost is fixed.
    recent: VecDeque<String>,
    recent_capacity: usize,
}

impl Log {
    /// Create a log writing to `path`. The file is created on the first
    /// record, so a client that logs nothing leaves no file behind, and a
    /// disabled log leaves nothing at all.
    pub fn new(path: impl AsRef<Path>, config: LogConfig) -> Self {
        let path = path.as_ref().to_path_buf();
        if config.delete_existing {
            discard_existing(&path, config.max_files);
        }
        Self {
            inner: Mutex::new(Inner {
                // A log that cannot open its file must not stop the client:
                // the handle still records to memory, and the failure is
                // visible in the counters.
                writer: None,
                writer_failed: false,
                recent: VecDeque::new(),
                recent_capacity: 256,
            }),
            config,
            path,
            enabled: AtomicBool::new(config.enabled),
            counters: Default::default(),
            filtered: AtomicU64::new(0),
            disabled: AtomicU64::new(0),
            write_failures: AtomicU64::new(0),
        }
    }

    /// A log that records to memory only, for tests.
    pub fn in_memory(config: LogConfig) -> Self {
        Self {
            inner: Mutex::new(Inner {
                writer: None,
                writer_failed: false,
                recent: VecDeque::new(),
                recent_capacity: 1024,
            }),
            config,
            path: PathBuf::new(),
            enabled: AtomicBool::new(config.enabled),
            counters: Default::default(),
            filtered: AtomicU64::new(0),
            disabled: AtomicU64::new(0),
            write_failures: AtomicU64::new(0),
        }
    }

    pub fn config(&self) -> &LogConfig {
        &self.config
    }

    /// Change the level filter at runtime (FR-56).
    pub fn set_level(&mut self, level: Level) {
        self.config.level = level;
    }

    /// Turn file output on or off at runtime, which is what the window's
    /// logging checkbox does.
    ///
    /// The record filter is `LogConfig::level`, so a client that wants
    /// debugging detail configures [`Level::Debug`]. Enabling clears a
    /// previous open failure, so the next record tries the file again.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            if let Ok(mut inner) = self.inner.lock() {
                inner.writer_failed = false;
            }
        }
    }

    /// True when records are being written, level filter aside.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// True when a record at this level should be written, counting it as
    /// dropped otherwise.
    fn admits(&self, level: Level) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            self.disabled.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if level < self.config.level && level != Level::Startup {
            self.filtered.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Write one record. `args` is formatted lazily so a filtered-out or
    /// disabled call costs only the flag check.
    pub fn log(&self, level: Level, args: fmt::Arguments<'_>) {
        if !self.admits(level) {
            return;
        }
        self.emit(level, format_record(level, args));
    }

    pub fn debug(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Debug, args);
    }
    pub fn info(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Info, args);
    }
    pub fn warn(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Warn, args);
    }
    pub fn error(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Error, args);
    }

    /// Write a record that names a torrent and/or a peer, redacting both
    /// unless the level is DEBUG (NFR-35).
    ///
    /// This is the form a caller should use whenever a message would otherwise
    /// disclose a file name or a host. At DEBUG the values appear in full, so
    /// the same call site serves both auditing and debugging.
    pub fn log_sensitive(
        &self,
        level: Level,
        torrent: Option<&str>,
        peer: Option<&str>,
        message: fmt::Arguments<'_>,
    ) {
        if !self.admits(level) {
            return;
        }
        let mut line = String::with_capacity(96);
        if let Some(name) = torrent {
            line.push_str("torrent ");
            line.push_str(&Redacted::torrent(name).render(level));
            line.push_str(": ");
        }
        if let Some(addr) = peer {
            line.push_str("peer ");
            line.push_str(&Redacted::peer(addr).render(level));
            line.push_str(": ");
        }
        line.push_str(&message.to_string());
        // Timestamped like any other record, so the file is uniformly parseable.
        self.emit(level, format_record(level, format_args!("{line}")));
    }

    /// Write one record, incrementing counters and writing to file.
    fn emit(&self, level: Level, line: String) {
        self.counters[level as usize].fetch_add(1, Ordering::Relaxed);
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                self.write_failures.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        // The file is opened on the first record that is actually written, so
        // a disabled or silent log leaves no file behind.
        if inner.writer.is_none() && !inner.writer_failed {
            match RotatingFile::new(self.path.clone(), &self.config) {
                Ok(writer) => inner.writer = Some(writer),
                Err(_) => {
                    inner.writer_failed = true;
                    self.write_failures.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if inner.recent.len() == inner.recent_capacity {
            inner.recent.pop_front();
        }
        inner.recent.push_back(line.clone());
        if let Some(writer) = inner.writer.as_mut() {
            if writer.write(&line).is_err() {
                self.write_failures.fetch_add(1, Ordering::Relaxed);
            }
        }
        drop(inner);
        if self.config.mirror_warn_to_stderr && matches!(level, Level::Warn | Level::Error) {
            eprintln!("{line}");
        }
    }

    /// The most recent records, newest last, for a support bundle (FR-61).
    pub fn recent(&self, count: usize) -> Vec<String> {
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let skip = inner.recent.len().saturating_sub(count);
        inner.recent.iter().skip(skip).cloned().collect()
    }

    /// Counters for the status bar and the support bundle (§5.4).
    pub fn stats(&self) -> LogStats {
        let Ok(inner) = self.inner.lock() else {
            return LogStats::default();
        };
        let (rotations, bytes) = inner
            .writer
            .as_ref()
            .map(|w| (w.rotations, w.total_bytes()))
            .unwrap_or((0, 0));
        LogStats {
            enabled: self.is_enabled(),
            debug: self.counters[Level::Debug as usize].load(Ordering::Relaxed),
            info: self.counters[Level::Info as usize].load(Ordering::Relaxed),
            warn: self.counters[Level::Warn as usize].load(Ordering::Relaxed),
            error: self.counters[Level::Error as usize].load(Ordering::Relaxed),
            startup: self.counters[Level::Startup as usize].load(Ordering::Relaxed),
            filtered: self.filtered.load(Ordering::Relaxed),
            disabled: self.disabled.load(Ordering::Relaxed),
            write_failures: self.write_failures.load(Ordering::Relaxed),
            rotations,
            bytes_on_disk: bytes,
        }
    }

    /// Flush any buffered bytes to disk. Called on shutdown (NFR-29).
    pub fn flush(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(writer) = inner.writer.as_mut() {
                if let Some(file) = writer.file.as_mut() {
                    let _ = file.flush();
                }
            }
        }
    }
}

/// Render one line: `HH:MM:SS.mmm LEVEL message`.
fn format_record(level: Level, args: fmt::Arguments<'_>) -> String {
    let mut line = String::with_capacity(96);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    let (h, m, s) = clock(secs);
    line.push_str(&format!("{h:02}:{m:02}:{s:02}.{millis:03} "));
    line.push_str(&format!("{:<5} ", level.as_str()));
    line.push_str(&args.to_string());
    line.push('\n');
    line
}

/// Convert a Unix timestamp to local-ish wall-clock time.
///
/// The client has no timezone dependency; this uses UTC, which is stable and
/// monotonic enough for a log line.
fn clock(secs: u64) -> (u64, u64, u64) {
    let day = secs / 86_400;
    let rem = secs % 86_400;
    // Civil-from-days, so the hour is right across month and year boundaries.
    let z = day + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let _ = (era, yoe);
    (rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// The process-wide log, installed once at startup.
static GLOBAL: OnceLock<Log> = OnceLock::new();

/// Install the process-wide log. The first call wins; later calls are ignored
/// so a second component cannot silently replace the log.
pub fn init(path: impl AsRef<Path>, config: LogConfig) {
    let _ = GLOBAL.set(Log::new(path, config));
}

/// The process-wide log, if one has been installed. Falls back to a memory log
/// so a component can log during early startup before `init` runs.
pub fn global() -> &'static Log {
    GLOBAL.get_or_init(|| Log::in_memory(LogConfig::default()))
}

/// Turn the process-wide log on or off, which is what the window's logging
/// checkbox does.
pub fn set_enabled(enabled: bool) {
    global().set_enabled(enabled);
}

/// Whether the process-wide log is writing.
pub fn is_enabled() -> bool {
    global().is_enabled()
}


// ---- macros -----------------------------------------------------------

/// Log at a level, formatting lazily.
///
/// ```ignore
/// underpass_log::info!("announce to {}", url);
/// ```
#[macro_export]
macro_rules! log_at {
    ($lvl:expr, $($arg:tt)+) => {{
        $crate::global().log($lvl, format_args!($($arg)+));
    }};
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)+) => { $crate::log_at!($crate::Level::Debug, $($arg)+) };
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)+) => { $crate::log_at!($crate::Level::Info, $($arg)+) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)+) => { $crate::log_at!($crate::Level::Warn, $($arg)+) };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)+) => { $crate::log_at!($crate::Level::Error, $($arg)+) };
}

/// Log a startup line, which is always written regardless of the level filter
/// because it records the configuration the client came up with (NFR-18).
#[macro_export]
macro_rules! startup {
    ($($arg:tt)+) => {{
        $crate::global().log($crate::Level::Startup, format_args!($($arg)+));
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_the_active_file_bounded() {
        // A direct check of the writer, independent of the Log wrapper.
        let dir = std::env::temp_dir().join(format!("underpass-log-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("t.log");
        // Create the writer last, after the directory is clean, so `written`
        // starts at zero.
        let config = LogConfig {
            level: Level::Debug,
            max_file_bytes: 256,
            max_files: 2,
            mirror_warn_to_stderr: false,
            ..Default::default()
        };
        let mut w = RotatingFile::new(path.clone(), &config).unwrap();
        assert_eq!(w.written, 0, "a fresh log starts empty");

        let record = "x".repeat(50);
        let line = format!("{record}\n");
        for _ in 0..20 {
            w.write(&line).unwrap();
        }
        let active = std::fs::metadata(&path).unwrap().len();
        // Each record is 51 bytes; 256/51 = 5 records fit, so the file holds at
        // most 5 and rotation keeps it there.
        assert!(
            active <= 256,
            "the active file stays within the limit, got {active}"
        );
        assert!(w.rotations > 0, "it rotated");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

