//! Whether a newer release is out (FR-71).
//!
//! The releases page redirects to the newest release, whose address ends in
//! its version, so one request answers the question. Nothing is downloaded or
//! run. The weekly check is off until the user turns it on (NFR-40).

use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use underpass_model::view::{UpdatePanel, UpdateResult, UpdateStatus};
use underpass_store::Store;

/// Setting: whether to look once a week, as 0 or 1.
const SETTING_WEEKLY: &str = "updates.weekly";
/// Setting: when a check last got an answer, in Unix seconds.
const SETTING_LAST_CHECK: &str = "updates.last_check";
/// Setting: the newest version the user was told of, so the weekly check
/// mentions each one once.
const SETTING_TOLD: &str = "updates.told";

const WEEK_SECS: u64 = 7 * 24 * 60 * 60;
/// A start is busy enough without a check.
const AFTER_START: Duration = Duration::from_secs(30);
/// How long the weekly check waits after one that failed.
const AFTER_FAILURE: Duration = Duration::from_secs(6 * 60 * 60);

pub(super) struct Updates {
    weekly: bool,
    last_check: u64,
    told: Option<String>,
    /// The earliest the weekly check may run.
    not_before: Instant,
    /// `--no-external-connectivity` (NFR-36).
    offline: bool,
    /// A check is under way, and whether the user asked for it.
    running: Option<bool>,
    result: Option<UpdateResult>,
    next_seq: u64,
    tx: mpsc::Sender<UpdateStatus>,
    rx: mpsc::Receiver<UpdateStatus>,
}

impl Updates {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            weekly: false,
            last_check: 0,
            told: None,
            not_before: Instant::now() + AFTER_START,
            offline: std::env::args().any(|a| a == "--no-external-connectivity"),
            running: None,
            result: None,
            next_seq: 1,
            tx,
            rx,
        }
    }

    pub(super) fn load(&mut self, store: &Store) {
        self.weekly = store.setting_u64(SETTING_WEEKLY).ok().flatten() == Some(1);
        self.last_check = store.setting_u64(SETTING_LAST_CHECK).ok().flatten().unwrap_or(0);
        self.told = store.setting_str(SETTING_TOLD).ok().flatten();
    }

    pub(super) fn panel(&self) -> UpdatePanel {
        UpdatePanel { weekly: self.weekly, checking: self.running.is_some(), result: self.result.clone() }
    }

    pub(super) fn set_weekly(&mut self, store: &Store, on: bool) {
        if let Err(e) = store.set_setting_u64(SETTING_WEEKLY, u64::from(on)) {
            super::report_failure(format!("Could not save the weekly update check: {e}"));
            return;
        }
        self.weekly = on;
    }

    /// Whether the weekly check should run now.
    fn due(&self, now: Instant, unix: u64) -> bool {
        self.weekly
            && !self.offline
            && self.running.is_none()
            && now >= self.not_before
            // A clock set back must not stop the checks.
            && (unix < self.last_check || unix - self.last_check >= WEEK_SECS)
    }

    /// Run the weekly check when it is due.
    pub(super) fn tick(&mut self) {
        if self.due(Instant::now(), unix_now()) {
            self.start(false);
        }
    }

    /// Look now. One check runs at a time; asking during the weekly one makes
    /// its answer the user's.
    pub(super) fn start(&mut self, asked: bool) {
        if let Some(running) = &mut self.running {
            *running |= asked;
            return;
        }
        self.running = Some(asked);
        if self.offline {
            let _ = self.tx.send(UpdateStatus::Failed("connections are turned off for this run".into()));
            super::inbox::wake_engine();
            return;
        }
        let tx = self.tx.clone();
        let queued = underpass_engine::net::spawn_blocking(move || {
            let _ = tx.send(check(&format!("{}/latest", underpass_version::RELEASES_URL)));
            super::inbox::wake_engine();
        });
        if queued.is_err() {
            let _ = self.tx.send(UpdateStatus::Failed("the check could not be started".into()));
        }
    }

    /// Take the answer of a check that finished.
    pub(super) fn collect(&mut self, store: &Store) {
        while let Ok(status) = self.rx.try_recv() {
            self.finished(store, status, unix_now());
        }
    }

    fn finished(&mut self, store: &Store, status: UpdateStatus, unix: u64) {
        let asked = self.running.take().unwrap_or(false);
        match &status {
            UpdateStatus::Failed(e) => {
                underpass_log::info!("update check failed: {e}");
                self.not_before = Instant::now() + AFTER_FAILURE;
            }
            _ => {
                self.last_check = unix;
                let _ = store.set_setting_u64(SETTING_LAST_CHECK, unix);
            }
        }
        let news = match &status {
            UpdateStatus::Available(version) => {
                let news = self.told.as_deref() != Some(version);
                self.told = Some(version.clone());
                let _ = store.set_setting_str(SETTING_TOLD, version);
                news
            }
            _ => false,
        };
        if asked || news {
            self.result = Some(UpdateResult { seq: self.next_seq, status });
            self.next_seq += 1;
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Ask `latest` where the newest release is.
fn check(latest: &str) -> UpdateStatus {
    match underpass_tracker::http::redirect_target(latest) {
        Ok(target) => judge(target.as_deref(), underpass_version::VERSION),
        Err(e) => UpdateStatus::Failed(e.to_string()),
    }
}

/// What the address of the newest release means for `current`. With no
/// release, the page redirects to the list instead of a tag.
fn judge(target: Option<&str>, current: &str) -> UpdateStatus {
    let Some(target) = target else {
        return UpdateStatus::Failed("the releases page gave an unexpected answer".into());
    };
    let Some((_, tag)) = target.split_once("/releases/tag/") else {
        return if target.trim_end_matches('/').ends_with("/releases") {
            UpdateStatus::NoRelease
        } else {
            UpdateStatus::Failed("the releases page gave an unexpected answer".into())
        };
    };
    match (parse_version(tag.strip_prefix('v').unwrap_or(tag)), parse_version(current)) {
        (Some(latest), Some(current)) if latest > current => {
            UpdateStatus::Available(latest.map(|n| n.to_string()).join("."))
        }
        (Some(_), Some(_)) => UpdateStatus::UpToDate,
        _ => UpdateStatus::Failed("the newest release has no version number this program knows".into()),
    }
}

/// `YYYY.M.D.HHMM`, in the order that compares.
fn parse_version(text: &str) -> Option<[u16; 4]> {
    let parts: Vec<u16> = text.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    const HERE: &str = "2026.12.22.905";

    fn tag(tag: &str) -> UpdateStatus {
        judge(Some(&format!("https://example.org/x/releases/tag/{tag}")), HERE)
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(tag("v2026.12.22.1300"), UpdateStatus::Available("2026.12.22.1300".into()));
        assert_eq!(tag("2027.1.1.0"), UpdateStatus::Available("2027.1.1.0".into()));
        assert_eq!(tag("v2026.12.22.905"), UpdateStatus::UpToDate);
        assert_eq!(tag("v2026.9.30.2359"), UpdateStatus::UpToDate, "an older release");
    }

    #[test]
    fn answers_without_a_version_are_told_apart() {
        assert_eq!(judge(Some("https://example.org/x/releases"), HERE), UpdateStatus::NoRelease);
        for odd in [Some("https://example.org/login"), None] {
            assert!(matches!(judge(odd, HERE), UpdateStatus::Failed(_)));
        }
        for odd in ["beta", "v1.2", "v2026.12.22.1300.1", "v2026.12.22.1300-rc", "v2026.12.22.99999"] {
            assert!(matches!(tag(odd), UpdateStatus::Failed(_)), "{odd}");
        }
    }

    #[test]
    fn a_check_reads_the_redirect_and_does_not_follow_it() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/x/releases", server.local_addr().unwrap());
        let location = format!("{base}/tag/v2999.1.1.0");
        let served = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = [0u8; 1024];
            let n = stream.read(&mut request).unwrap();
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        assert_eq!(check(&format!("{base}/latest")), UpdateStatus::Available("2999.1.1.0".into()));
        let request = served.join().unwrap();
        assert!(request.starts_with("GET /x/releases/latest HTTP/1.1\r\n"), "{request}");
        assert!(!request.to_ascii_lowercase().contains("cookie"));
    }

    #[test]
    fn the_weekly_check_is_off_until_asked_for_and_then_weekly() {
        let store = Store::open_in_memory().unwrap();
        let mut updates = Updates::new();
        updates.offline = false;
        updates.load(&store);
        let later = Instant::now() + AFTER_START * 2;
        let now = 1_800_000_000;
        assert!(!updates.due(later, now), "off by default");
        updates.set_weekly(&store, true);
        assert!(updates.due(later, now));
        assert!(!updates.due(Instant::now(), now), "not while starting");
        updates.finished(&store, UpdateStatus::UpToDate, now);
        let mut again = Updates::new();
        again.offline = false;
        again.load(&store);
        assert!(again.weekly);
        assert!(!again.due(later, now + WEEK_SECS - 1));
        assert!(again.due(later, now + WEEK_SECS));
        assert!(again.due(later, now - 5), "the clock was set back");
        again.finished(&store, UpdateStatus::Failed("no".into()), now + WEEK_SECS);
        assert!(!again.due(later, now + WEEK_SECS), "a failure waits before the next try");
        again.offline = true;
        assert!(!again.due(later + AFTER_FAILURE, now + WEEK_SECS));
    }

    #[test]
    fn a_weekly_check_speaks_up_once_for_each_version() {
        let store = Store::open_in_memory().unwrap();
        let mut updates = Updates::new();
        let mut run = |asked: bool, status: UpdateStatus| {
            updates.running = Some(asked);
            updates.finished(&store, status, 1);
            updates.result.as_ref().map(|r| r.seq)
        };
        let new = |v: &str| UpdateStatus::Available(v.into());
        assert_eq!(run(false, UpdateStatus::UpToDate), None);
        assert_eq!(run(false, UpdateStatus::Failed("no".into())), None);
        assert_eq!(run(false, new("1.1.1.1")), Some(1));
        assert_eq!(run(false, new("1.1.1.1")), Some(1), "already told");
        assert_eq!(run(true, new("1.1.1.1")), Some(2), "but asking always answers");
        assert_eq!(run(true, UpdateStatus::UpToDate), Some(3));
        assert_eq!(run(false, new("1.1.1.2")), Some(4));
    }
}
