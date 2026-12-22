//! Log tests: level filtering, redaction, rotation, the total size cap, and
//! concurrent writes (FR-60, FR-61, NFR-35, NFR-39, AC-30).

use underpass_log::{Log, LogConfig, LogStats, Redacted, Level};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("underpass-log-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("underpass.log")
}

fn config(level: Level) -> LogConfig {
    LogConfig {
        level,
        mirror_warn_to_stderr: false,
        ..Default::default()
    }
}

// ---- level filtering --------------------------------------------------

#[test]
fn records_below_the_filter_are_dropped() {
    let log = Log::in_memory(config(Level::Warn));
    log.log(Level::Debug, format_args!("debug line"));
    log.log(Level::Info, format_args!("info line"));
    log.log(Level::Warn, format_args!("warn line"));
    log.log(Level::Error, format_args!("error line"));

    let recent = log.recent(10);
    assert_eq!(recent.len(), 2, "only WARN and ERROR are kept");
    assert!(recent[0].contains("warn line"));
    assert!(recent[1].contains("error line"));
    let stats = log.stats();
    assert_eq!(stats.filtered, 2, "the two dropped records are counted");
}

#[test]
fn a_record_line_carries_a_timestamp_and_level() {
    let log = Log::in_memory(config(Level::Debug));
    log.log(Level::Info, format_args!("hello"));
    let line = &log.recent(1)[0];
    // HH:MM:SS.mmm LEVEL message
    assert!(line.contains("INFO"), "level is present: {line}");
    assert!(line.contains("hello"));
    assert!(line.ends_with('\n'), "a record is a complete line");
    // The timestamp is the leading token, with dots separating subseconds.
    let stamp = line.split_whitespace().next().unwrap();
    assert_eq!(stamp.split(':').count(), 3, "time has three parts: {stamp}");
    assert!(stamp.contains('.'), "milliseconds are present: {stamp}");
}

#[test]
fn startup_lines_bypass_the_filter() {
    // The startup line records the configuration the client came up with
    // (NFR-18), so it is written even when the filter is above it.
    let log = Log::in_memory(config(Level::Error));
    log.log(Level::Startup, format_args!("hashing path: sha-ni"));
    assert_eq!(log.recent(1).len(), 1, "the startup line is always written");
    assert!(log.recent(1)[0].contains("sha-ni"));
}

#[test]
fn counters_track_each_level() {
    let log = Log::in_memory(config(Level::Debug));
    log.log(Level::Debug, format_args!("a"));
    log.log(Level::Info, format_args!("b"));
    log.log(Level::Info, format_args!("c"));
    log.log(Level::Warn, format_args!("d"));
    log.log(Level::Error, format_args!("e"));
    let s: LogStats = log.stats();
    assert_eq!(s.debug, 1);
    assert_eq!(s.info, 2);
    assert_eq!(s.warn, 1);
    assert_eq!(s.error, 1);
}

#[test]
fn changing_the_level_takes_effect() {
    let mut log = Log::in_memory(config(Level::Error));
    log.log(Level::Info, format_args!("hidden"));
    assert!(log.recent(10).is_empty());
    log.set_level(Level::Debug);
    log.log(Level::Info, format_args!("shown"));
    assert_eq!(log.recent(10).len(), 1);
}

// ---- redaction --------------------------------------------------------

#[test]
fn a_torrent_name_is_redacted_at_info_and_above() {
    // NFR-35, AC-30: the file name must not appear at INFO.
    let log = Log::in_memory(config(Level::Debug));
    log.log_sensitive(
        Level::Info,
        Some("ubuntu-24.04-desktop.iso"),
        None,
        format_args!("download started"),
    );
    let line = &log.recent(1)[0];
    assert!(!line.contains("ubuntu-24.04"), "the name must not appear: {line}");
    assert!(line.contains("<torrent redacted>"), "a placeholder appears: {line}");
    assert!(line.contains("download started"), "the message survives");
}

#[test]
fn a_torrent_name_is_visible_at_debug() {
    let log = Log::in_memory(config(Level::Debug));
    log.log_sensitive(
        Level::Debug,
        Some("ubuntu-24.04-desktop.iso"),
        None,
        format_args!("piece verified"),
    );
    let line = &log.recent(1)[0];
    assert!(line.contains("ubuntu-24.04"), "DEBUG may name it: {line}");
}

#[test]
fn a_peer_address_is_redacted_at_info_and_above() {
    let log = Log::in_memory(config(Level::Debug));
    log.log_sensitive(
        Level::Warn,
        Some("movie.mkv"),
        Some("203.0.113.9:51413"),
        format_args!("connection dropped"),
    );
    let line = &log.recent(1)[0];
    assert!(!line.contains("203.0.113.9"), "the address must not appear: {line}");
    assert!(!line.contains("51413"), "nor the port: {line}");
    assert!(line.contains("<peer redacted>"));
    assert!(line.contains("<torrent redacted>"));
}

#[test]
fn a_peer_address_is_visible_at_debug() {
    let log = Log::in_memory(config(Level::Debug));
    log.log_sensitive(Level::Debug, None, Some("203.0.113.9:51413"), format_args!("handshake"));
    assert!(log.recent(1)[0].contains("203.0.113.9"));
}

#[test]
fn every_level_from_info_up_redacts() {
    for level in [Level::Info, Level::Warn, Level::Error, Level::Startup] {
        let log = Log::in_memory(config(Level::Debug));
        log.log_sensitive(level, Some("secret.mkv"), Some("1.2.3.4:1"), format_args!("x"));
        let line = &log.recent(1)[0];
        assert!(!line.contains("secret.mkv"), "{level} leaked the name: {line}");
        assert!(!line.contains("1.2.3.4"), "{level} leaked the address: {line}");
    }
}

#[test]
fn plain_values_are_never_redacted() {
    let log = Log::in_memory(config(Level::Debug));
    log.log_sensitive(Level::Info, None, None, format_args!("listening on port 6881"));
    assert!(log.recent(1)[0].contains("6881"));
}

#[test]
fn redacted_renders_by_level() {
    assert_eq!(
        Redacted::torrent("a.mkv").render(Level::Info),
        "<torrent redacted>"
    );
    assert_eq!(Redacted::torrent("a.mkv").render(Level::Debug), "a.mkv");
    assert_eq!(Redacted::peer("1.2.3.4:1").render(Level::Warn), "<peer redacted>");
    assert_eq!(Redacted::peer("1.2.3.4:1").render(Level::Debug), "1.2.3.4:1");
    assert_eq!(Redacted::plain("6881").render(Level::Error), "6881");
}

#[test]
fn no_record_above_info_leaks_a_name_or_address() {
    // The blanket check behind NFR-35: scan every emitted line.
    let log = Log::in_memory(config(Level::Debug));
    for level in [Level::Info, Level::Warn, Level::Error, Level::Startup] {
        log.log_sensitive(
            level,
            Some("private-document.pdf"),
            Some("198.51.100.7:1234"),
            format_args!("event"),
        );
    }
    let all = log.recent(100);
    assert_eq!(all.len(), 4);
    for line in &all {
        assert!(!line.contains("private-document"), "leaked: {line}");
        assert!(!line.contains("198.51.100.7"), "leaked: {line}");
    }
}

// ---- runtime enable/disable and a fresh log per run -------------------

#[test]
fn a_disabled_log_writes_no_file() {
    // The client starts with logging off; nothing may reach the disk until the
    // user asks for it.
    let path = scratch("disabled");
    let log = Log::new(
        &path,
        LogConfig {
            enabled: false,
            ..config(Level::Debug)
        },
    );
    assert!(!log.is_enabled());
    log.log(Level::Info, format_args!("before enabling"));
    assert!(!path.exists(), "a disabled log creates no file");
    assert!(log.recent(10).is_empty(), "and keeps no records");

    log.set_enabled(true);
    log.log(Level::Info, format_args!("after enabling"));
    log.flush();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("after enabling"), "records flow once enabled");
    assert!(
        !text.contains("before enabling"),
        "records from before it was enabled are not replayed"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn enabling_and_disabling_are_counted() {
    let log = Log::in_memory(LogConfig {
        enabled: false,
        ..config(Level::Debug)
    });
    log.log(Level::Info, format_args!("dropped one"));
    log.log(Level::Info, format_args!("dropped two"));
    let stats = log.stats();
    assert!(!stats.enabled);
    assert_eq!(stats.disabled, 2, "disabled records are counted");
    assert_eq!(stats.info, 0, "and not counted as written records");

    log.set_enabled(true);
    log.log(Level::Info, format_args!("written"));
    let stats = log.stats();
    assert!(stats.enabled);
    assert_eq!(stats.info, 1);
    assert_eq!(log.recent(10).len(), 1);
}

#[test]
fn disabling_stops_writing_to_the_file() {
    let path = scratch("stopping");
    let log = Log::new(&path, config(Level::Debug));
    log.log(Level::Info, format_args!("kept"));
    log.flush();
    log.set_enabled(false);
    log.log(Level::Info, format_args!("dropped"));
    log.flush();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("kept"));
    assert!(!text.contains("dropped"));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn startup_deletes_the_previous_log() {
    // "Delete any existing log at startup": what is on disk after a run
    // describes that run only.
    let path = scratch("fresh");
    {
        let log = Log::new(&path, config(Level::Debug));
        log.log(Level::Info, format_args!("previous session"));
        log.flush();
    }
    assert!(path.exists(), "the first session wrote a log");

    let log = Log::new(
        &path,
        LogConfig {
            delete_existing: true,
            ..config(Level::Debug)
        },
    );
    assert!(!path.exists(), "the old log is gone at startup");
    log.log(Level::Info, format_args!("current session"));
    log.flush();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("previous session"));
    assert!(text.contains("current session"));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn startup_deletion_removes_the_archives_too() {
    let path = scratch("fresh-archives");
    let dir = path.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, "active").unwrap();
    std::fs::write(dir.join("underpass.1.log"), "one").unwrap();
    std::fs::write(dir.join("underpass.2.log"), "two").unwrap();

    let _log = Log::new(
        &path,
        LogConfig {
            delete_existing: true,
            max_files: 2,
            ..config(Level::Debug)
        },
    );
    assert!(!path.exists(), "the active log is removed");
    assert!(!dir.join("underpass.1.log").exists(), "archive 1 is removed");
    assert!(!dir.join("underpass.2.log").exists(), "archive 2 is removed");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_startup_line_is_not_counted_as_debug() {
    // Startup lines bypass the filter, so they get their own counter rather
    // than being folded into the first level.
    let log = Log::in_memory(config(Level::Debug));
    log.log(Level::Startup, format_args!("sha-1 path: avx2"));
    let stats = log.stats();
    assert_eq!(stats.startup, 1);
    assert_eq!(stats.debug, 0);
}

// ---- file output and rotation ----------------------------------------

#[test]
fn writes_to_a_file_and_creates_parents() {
    let path = scratch("basic");
    let log = Log::new(&path, config(Level::Debug));
    log.log(Level::Info, format_args!("first line"));
    log.flush();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("first line"), "the record reached the file");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn appends_rather_than_truncating_on_restart() {
    let path = scratch("append");
    {
        let log = Log::new(&path, config(Level::Debug));
        log.log(Level::Info, format_args!("session one"));
        log.flush();
    }
    {
        // A restart must continue the file, not wipe it (NFR-22 recovery).
        let log = Log::new(&path, config(Level::Debug));
        log.log(Level::Info, format_args!("session two"));
        log.flush();
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("session one"), "the first session survives");
    assert!(text.contains("session two"), "the second session is appended");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn rotates_at_the_size_limit() {
    let path = scratch("rotate");
    // A tiny limit so a handful of records trigger a rotation.
    let log = Log::new(
        &path,
        LogConfig {
            level: Level::Debug,
            max_file_bytes: 256,
            max_files: 2,
            mirror_warn_to_stderr: false,
            ..Default::default()
        },
    );
    for i in 0..50 {
        log.log(Level::Info, format_args!("record {i} with some padding text"));
    }
    log.flush();

    let stats = log.stats();
    assert!(stats.rotations > 0, "the log rotated");
    // The active file may exceed its limit by at most one record: a single
    // line is never split across a rotation, so it is written whole.
    let one_record = "00:00:00.000 INFO  record 0 with some padding text\n".len() as u64;
    let active = std::fs::metadata(&path).unwrap().len();
    assert!(
        active <= 256 + one_record,
        "the active file is at most one record over the limit: {active}"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn total_size_is_capped() {
    // NFR-39: 1 MiB x 5 files is 5 MiB total.
    let path = scratch("cap");
    let log = Log::new(
        &path,
        LogConfig {
            level: Level::Debug,
            max_file_bytes: 4096,
            max_files: 5,
            mirror_warn_to_stderr: false,
            ..Default::default()
        },
    );
    // Write far more than 6 * 4096 bytes.
    for i in 0..500 {
        log.log(Level::Info, format_args!("record {i} padded to force rotation"));
    }
    log.flush();

    let dir = path.parent().unwrap();
    let mut total = 0u64;
    let mut files = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        total += entry.metadata().unwrap().len();
        files += 1;
    }
    // One active file plus at most `max_files` archives.
    assert!(
        files <= 6,
        "at most 6 files are kept, found {files}"
    );
    assert!(
        total <= 6 * 4096 + 4096,
        "total log size stays bounded, got {total}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_newest_records_survive_rotation() {
    let path = scratch("newest");
    let log = Log::new(
        &path,
        LogConfig {
            level: Level::Debug,
            max_file_bytes: 512,
            max_files: 3,
            mirror_warn_to_stderr: false,
            ..Default::default()
        },
    );
    for i in 0..100 {
        log.log(Level::Info, format_args!("entry {i}"));
    }
    log.flush();

    // The most recent entry must be readable in one of the kept files, either
    // the active one or the newest archive.
    let dir = path.parent().unwrap();
    let mut all = String::new();
    all.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
    all.push_str(&std::fs::read_to_string(dir.join("underpass.1.log")).unwrap_or_default());
    assert!(
        all.contains("entry 99"),
        "the newest record is retained: {all:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn recent_records_are_bounded_in_memory() {
    // The in-memory ring is fixed, so a long session cannot grow the process.
    let log = Log::in_memory(config(Level::Debug));
    for i in 0..5000 {
        log.log(Level::Info, format_args!("line {i}"));
    }
    let recent = log.recent(100_000);
    assert!(
        recent.len() <= 1024,
        "the ring is bounded, got {}",
        recent.len()
    );
    // The newest is kept.
    assert!(recent.last().unwrap().contains("line 4999"));
}

// ---- concurrency ------------------------------------------------------

#[test]
fn concurrent_writers_do_not_corrupt_the_log() {
    // FR-42: the UI thread and the engine both log. The mutex keeps records
    // whole.
    let path = scratch("concurrent");
    let log = Arc::new(Log::new(&path, config(Level::Debug)));
    let mut handles = Vec::new();
    for t in 0..8 {
        let log = Arc::clone(&log);
        handles.push(thread::spawn(move || {
            for i in 0..100 {
                log.log(Level::Info, format_args!("thread {t} record {i}"));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    log.flush();

    let stats = log.stats();
    assert_eq!(stats.info, 800, "every record was counted");
    let text = std::fs::read_to_string(&path).unwrap();
    // Each line is whole: a timestamp, a level, and a message.
    for line in text.lines() {
        assert!(
            line.contains("INFO") && line.contains("thread "),
            "a record was interleaved: {line}"
        );
    }
    assert_eq!(text.lines().count(), 800, "no record was lost or merged");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_shared_handle_logs_from_many_threads_to_memory() {
    let log = Arc::new(Log::in_memory(config(Level::Debug)));
    let mut handles = Vec::new();
    for t in 0..4 {
        let log = Arc::clone(&log);
        handles.push(thread::spawn(move || {
            for i in 0..50 {
                log.log_sensitive(
                    Level::Info,
                    Some("file.mkv"),
                    Some("10.0.0.1:1"),
                    format_args!("t{t} i{i}"),
                );
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(log.stats().info, 200);
    for line in log.recent(1000) {
        assert!(!line.contains("file.mkv"), "redaction held under concurrency");
    }
}

// ---- level parsing ----------------------------------------------------

#[test]
fn levels_parse_and_render() {
    assert_eq!(Level::parse("debug"), Some(Level::Debug));
    assert_eq!(Level::parse("INFO"), Some(Level::Info));
    assert_eq!(Level::parse("Warning"), Some(Level::Warn));
    assert_eq!(Level::parse("err"), Some(Level::Error));
    assert_eq!(Level::parse("nonsense"), None);
    assert_eq!(Level::Info.as_str(), "INFO");
    assert!(Level::Debug < Level::Info);
    assert!(Level::Warn < Level::Error);
}
