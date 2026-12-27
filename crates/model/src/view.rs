//! The view model the UI renders: an immutable snapshot published by the
//! engine at a fixed rate (FR-42, FR-43, D-10).
//!
//! The UI thread never touches the engine or the store. The engine posts a
//! snapshot; the window paints from it. That is what keeps the window
//! responsive while a torrent verifies or moves (FR-51), and it is why the
//! snapshot owns plain data rather than references into the engine.

use std::collections::BTreeMap;
use std::sync::Arc;

/// A torrent's user-visible state (FR-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiState {
    Metadata,
    Checking,
    Downloading,
    Seeding,
    Paused,
    Queued,
    Error,
    Stopped,
    Done,
}

impl UiState {
    pub fn as_str(self) -> &'static str {
        match self {
            UiState::Metadata => "metadata",
            UiState::Checking => "checking",
            UiState::Downloading => "downloading",
            UiState::Seeding => "seeding",
            UiState::Paused => "paused",
            UiState::Queued => "queued",
            UiState::Error => "error",
            UiState::Stopped => "stopped",
            UiState::Done => "done",
        }
    }

    /// The colour key the window uses to tint a row.
    pub fn is_active(self) -> bool {
        matches!(self, UiState::Downloading | UiState::Seeding | UiState::Done)
    }
    pub fn is_problem(self) -> bool {
        matches!(self, UiState::Error)
    }
    /// States where nothing is moving by the user's choice or the queue, which
    /// the list greys out so the working torrents stand out.
    pub fn is_idle(self) -> bool {
        matches!(self, UiState::Paused | UiState::Stopped | UiState::Queued)
    }
}

/// One row of the torrent list (FR-37).
#[derive(Debug, Clone, PartialEq)]
pub struct TorrentRow {
    pub id: i64,
    pub priority: underpass_core::TorrentPriority,
    pub name: String,
    pub state: UiState,
    /// 0.0 to 1.0.
    pub fraction: f32,
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes per second over the last sample.
    pub download_rate: u64,
    pub upload_rate: u64,
    pub connected_peers: u32,
    pub known_peers: u32,
    /// Addresses banned from this torrent for sending bad data
    /// (PLAN-banning.md).
    pub banned_peers: u32,
    pub peers: Arc<[PeerRow]>,
    pub trackers: Arc<[TrackerRow]>,
    /// A short status reason, when one applies (FR-14).
    pub reason: Option<String>,
    /// Exact byte counts for the tooltip (FR-44).
    pub total_length: u64,
    pub piece_count: u32,
    pub completed_pieces: u32,
    pub download_dir: String,
    /// The torrent's files, relative to `download_dir`, for the confirmation
    /// that names them before a delete (FR-49). Shared rather than cloned, so
    /// the snapshot stays cheap to publish (FR-43).
    pub files: Arc<[String]>,
    /// Each file's size in bytes, parallel to `files`.
    pub file_sizes: Arc<[u64]>,
    /// How far along each file is, as a percentage, parallel to `files`
    /// (FR-53). Derived from piece state rather than tracked, so a multi-file
    /// torrent shows per-file progress without any second bookkeeping.
    pub file_progress: Arc<[u32]>,
    pub file_priorities: Arc<[underpass_core::FilePriority]>,
    /// When this torrent stops seeding (FR-10).
    pub seeding: underpass_core::SeedLimits,
    /// The per-torrent speed limits in bytes per second, `None` for none
    /// (FR-9).
    pub download_limit: Option<u64>,
    pub upload_limit: Option<u64>,
    /// True when the engine flagged a hybrid hash-set disagreement (FR-3).
    pub unreconcilable: bool,
    /// One entry per piece, true when the piece is held and verified. This is
    /// what the piece map draws (FR-37).
    ///
    /// Shared rather than copied: a large torrent has hundreds of thousands of
    /// pieces and the snapshot is republished at 4 Hz, so cloning this per row
    /// per frame would cost more than the map draws.
    pub piece_states: Arc<[bool]>,
    /// The pieces currently being assembled, ascending. The map draws block
    /// detail for these, since a piece mid-download is the only one whose
    /// sub-piece state is interesting.
    pub active_pieces: Arc<[u32]>,
    /// Block progress within a piece, as `(held, total)`, for the map's detail
    /// row. Parallel to `active_pieces`.
    pub active_progress: Arc<[(u32, u32)]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRow {
    pub address: String,
    pub transport: &'static str,
    pub download_rate: u64,
    pub upload_rate: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerRow {
    pub url: String,
    /// Lower tiers are announced to first.
    pub tier: usize,
    pub status: &'static str,
    pub next_announce_in: Option<u64>,
}

impl TorrentRow {
    pub fn file_priority(&self, index: usize) -> underpass_core::FilePriority {
        self.file_priorities.get(index).copied().unwrap_or_default()
    }
    /// The progress text shown in the list, e.g. "42.3%".
    pub fn percent(&self) -> String {
        format!("{:.1}%", self.fraction * 100.0)
    }

    /// A byte count in the units chosen in Settings, e.g. "1.4 GB".
    pub fn human_bytes(n: u64) -> String {
        crate::units::current().format_size(n)
    }

    /// A rate in bytes per second, in the units chosen in Settings, e.g.
    /// "1.4 MB/s".
    pub fn human_speed(n: u64) -> String {
        crate::units::current().format_speed(n)
    }

    /// A rate for the list, or blank when nothing is moving, so idle rows do
    /// not fill the list with "0 B/s".
    pub fn human_rate(n: u64) -> String {
        if n == 0 {
            String::new()
        } else {
            Self::human_speed(n)
        }
    }

    /// The state cell: the state, followed by the reason when there is one
    /// (FR-14, FR-37), e.g. "downloading: no seeds". A reason that already
    /// names the state ("waiting for metadata") stands alone, so the cell
    /// does not say the same word twice.
    pub fn state_text(&self) -> String {
        let state = self.state.as_str();
        match self.reason.as_deref().filter(|r| !r.is_empty()) {
            Some(reason) if reason.contains(state) => reason.to_string(),
            Some(reason) => format!("{state}: {reason}"),
            None => state.to_string(),
        }
    }

    /// The size cell, blank while the size is unknown (a magnet without
    /// metadata).
    pub fn size_text(&self) -> String {
        if self.total_length == 0 {
            String::new()
        } else {
            Self::human_total(self)
        }
    }

    /// Seconds until the download finishes at the current rate. `None` when the
    /// torrent is not downloading or the size is unknown; `Some(None)` when it
    /// is downloading but nothing is arriving.
    pub fn eta_secs(&self) -> Option<Option<u64>> {
        if self.state != UiState::Downloading || self.total_length == 0 {
            return None;
        }
        let remaining = (self.total_length as f64 * (1.0 - self.fraction as f64)).max(0.0) as u64;
        if self.download_rate == 0 {
            return Some(None);
        }
        Some(Some(remaining.div_ceil(self.download_rate)))
    }

    /// The ETA cell, e.g. "12m 05s", "\u{221e}" when stalled, blank when not
    /// downloading.
    pub fn eta_text(&self) -> String {
        match self.eta_secs() {
            None => String::new(),
            Some(None) => "\u{221e}".to_string(),
            Some(Some(secs)) => human_duration(secs),
        }
    }

    pub fn human_downloaded(&self) -> String {
        Self::human_bytes(self.downloaded)
    }
    pub fn human_total(&self) -> String {
        Self::human_bytes(self.total_length)
    }

    /// Connected and known peers, and how many are banned when any are.
    pub fn peers_text(&self) -> String {
        match self.banned_peers {
            0 => format!("{}/{}", self.connected_peers, self.known_peers),
            n => format!("{}/{}, {n} banned", self.connected_peers, self.known_peers),
        }
    }

    /// The tooltip text (FR-44).
    pub fn tooltip(&self) -> String {
        let peers = self.peers_text();
        let rate = format!(
            "\u{2193} {}  \u{2191} {}",
            Self::human_speed(self.download_rate),
            Self::human_speed(self.upload_rate)
        );
        let pieces = format!("{}/{} pieces", self.completed_pieces, self.piece_count);
        let reason = self
            .reason
            .as_deref()
            .map(|r| format!("  ({r})"))
            .unwrap_or_default();
        format!(
            "{}\n{} of {}\n{peers} peers\n{pieces}\n{rate}{reason}",
            self.name,
            self.human_downloaded(),
            self.human_total()
        )
    }
}

/// A short duration with its two largest units, e.g. "45s", "12m 05s",
/// "3h 12m", "2d 4h". Anything past 100 days reads as "\u{221e}", since a
/// figure that large is noise rather than an estimate.
pub fn human_duration(secs: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    match secs {
        s if s < MINUTE => format!("{s}s"),
        s if s < HOUR => format!("{}m {:02}s", s / MINUTE, s % MINUTE),
        s if s < DAY => format!("{}h {:02}m", s / HOUR, (s % HOUR) / MINUTE),
        s if s < 100 * DAY => format!("{}d {}h", s / DAY, (s % DAY) / HOUR),
        _ => "\u{221e}".to_string(),
    }
}

/// A failed action the window should tell the user about (FR-50).
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    /// Increases with each notice, so the window can tell new ones from ones
    /// it has already shown.
    pub seq: u64,
    pub message: String,
}

/// Global status-bar fields (FR-41).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusBar {
    pub download_rate: u64,
    pub upload_rate: u64,
    pub total_peers: u32,
    pub listen_port: u16,
    /// "mapped", "unmapped", or "off".
    pub mapping: String,
    /// Live thread count, shown for support (NFR-13).
    pub threads: u32,
    /// Live private bytes, shown for support (§5.4).
    pub private_bytes: u64,
    /// Resonations refused, shown when the budget is hit (NFR-7).
    pub budget_refusals: u64,
    /// The VPN tunnel, when torrent traffic runs through one.
    pub vpn: Option<VpnStatus>,
}

/// The VPN state the status bar shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnStatus {
    /// The tunnel is ready to carry traffic. When false the kill switch holds every transfer.
    pub connected: bool,
    /// This side's address inside the tunnel, once known.
    pub address: Option<String>,
    pub kind: VpnKind,
    pub traffic: Option<VpnTraffic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VpnTraffic {
    pub sent: u64,
    pub received: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VpnKind {
    Embedded {
        config_filename: Option<String>,
        endpoint: std::net::SocketAddr,
        handshake_age: Option<std::time::Duration>,
    },
    Adapter {
        name: String,
        index: Option<u32>,
    },
}

#[derive(Debug,Clone,PartialEq,Default)]
pub struct PluginView {
    pub id:String,
    pub name:String,
    pub enabled:bool,
    pub requested:bool,
    /// The plugin turns on or off as soon as the change is saved, not on the
    /// next start.
    pub switches_live: bool,
    pub settings:Vec<SettingView>,
}
/// The picker the settings dialog offers beside a setting's text field.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Default)]
pub enum Browse {
    #[default]
    None,
    /// A file: the picker lists `description` files matching `pattern`.
    File { description:&'static str, pattern:&'static str },
    Folder,
}
/// One plugin setting as the settings dialog shows it.
#[derive(Debug,Clone,PartialEq,Default)]
pub struct SettingView {
    pub key:String,
    pub label:String,
    pub value:String,
    pub browse:Browse,
}
#[derive(Debug,Clone,PartialEq,Default)]
pub struct PluginPanel {
    pub plugins:Vec<PluginView>,
    pub menus:Vec<(&'static str,&'static str,&'static str)>,
    pub column:Option<&'static str>,
    pub cells:BTreeMap<i64,String>,
}

/// The update check, for the Help menu (FR-71).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatePanel {
    /// The weekly check is on.
    pub weekly: bool,
    /// A check is under way.
    pub checking: bool,
    /// The newest answer to show, numbered so the window shows it once.
    pub result: Option<UpdateResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateResult {
    pub seq: u64,
    pub status: UpdateStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate,
    /// This newer version is out.
    Available(String),
    /// Nothing has been published.
    NoRelease,
    /// Why the check gave no answer.
    Failed(String),
}

/// Everything the window paints, in one immutable value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ViewModel {
    pub plugins:PluginPanel,
    pub torrents: Vec<TorrentRow>,
    pub status: StatusBar,
    /// When the displayed transfer rates were last measured.
    pub rate_sampled_at: Option<std::time::Instant>,
    /// The folder the user last saved a torrent into, which the add flow
    /// suggests next time. The engine keeps it in the settings table, because
    /// the window does no I/O of its own (FR-42).
    pub last_download_dir: Option<String>,
    /// The folder set under Options, which every add saves into without
    /// asking. `None` means each add asks.
    pub default_download_dir: Option<String>,
    /// How peer connections use protocol encryption, set under Options.
    pub encryption: underpass_core::EncryptionMode,
    /// The saved settings, for the settings dialog. `None` until the engine
    /// has read them.
    pub settings: Option<crate::Settings>,
    /// What each torrent picks differently from the piece-picking settings,
    /// by torrent id; a torrent that follows them all is absent.
    pub picking_overrides: Arc<std::collections::BTreeMap<i64, underpass_core::TorrentPicking>>,
    /// Recent failures of the user's own actions, oldest first, for the
    /// window to show once each (FR-50).
    pub notices: Vec<Notice>,
    pub updates: UpdatePanel,
    /// Bumped each time the snapshot changes, so the window can skip a repaint
    /// when nothing moved (FR-43).
    pub revision: u64,
}

impl ViewModel {
    pub fn row(&self, id: i64) -> Option<&TorrentRow> {
        self.torrents.iter().find(|r| r.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.torrents.is_empty()
    }

    /// Aggregate rates across every torrent, for the status bar.
    pub fn totals(&self) -> (u64, u64, u32) {
        let mut down = 0;
        let mut up = 0;
        let mut peers = 0;
        for t in &self.torrents {
            down += t.download_rate;
            up += t.upload_rate;
            peers += t.connected_peers;
        }
        (down, up, peers)
    }
}

pub use crate::command::Command;

/// A map of torrent id to the rate of the previous sample, so the window can
/// show a rate rather than a total (FR-37).
#[derive(Debug, Default)]
pub struct RateTracker {
    previous: BTreeMap<i64, (u64, u64)>,
}

impl RateTracker {
    /// Compute per-torrent rates given the current byte totals and the
    /// elapsed time since the last call.
    pub fn sample(
        &mut self,
        totals: &[(i64, u64, u64)],
        elapsed_secs: f64,
    ) -> BTreeMap<i64, (u64, u64)> {
        let mut out = BTreeMap::new();
        if elapsed_secs <= 0.0 {
            return out;
        }
        for (id, downloaded, uploaded) in totals {
            let (down, up) = self.previous.get(id).copied().unwrap_or((0, 0));
            let dr = downloaded.saturating_sub(down);
            let ur = uploaded.saturating_sub(up);
            out.insert(
                *id,
                ((dr as f64 / elapsed_secs) as u64, (ur as f64 / elapsed_secs) as u64),
            );
            self.previous.insert(*id, (*downloaded, *uploaded));
        }
        out
    }

    /// Forget a torrent that was removed, so its rate is not carried forward.
    pub fn forget(&mut self, id: i64) {
        self.previous.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, name: &str) -> TorrentRow {
        TorrentRow {
            priority: Default::default(),
            id,
            name: name.to_string(),
            state: UiState::Downloading,
            fraction: 0.5,
            downloaded: 512,
            uploaded: 64,
            download_rate: 1024,
            upload_rate: 512,
            connected_peers: 3,
            known_peers: 8,
            banned_peers: 0,
            peers: Arc::from([]),
            trackers: Arc::from([]),
            reason: None,
            total_length: 1024,
            piece_count: 4,
            completed_pieces: 2,
            download_dir: "C:\\Downloads".into(),
            files: Arc::from(Vec::<String>::new()),
            file_sizes: Arc::from(Vec::<u64>::new()),
            file_progress: Arc::from(vec![50u32, 100u32]),
            file_priorities: Arc::from([]),
            seeding: Default::default(),
            download_limit: None,
            upload_limit: None,
            unreconcilable: false,
            piece_states: Arc::from(vec![true, true, false, false]),
            active_pieces: Arc::from(vec![2u32]),
            active_progress: Arc::from(vec![(1u32, 4u32)]),
        }
    }

    #[test]
    fn percent_formats_to_one_decimal() {
        assert_eq!(row(1, "x").percent(), "50.0%");
        let mut r = row(1, "x");
        r.fraction = 0.423;
        assert_eq!(r.percent(), "42.3%");
    }

    #[test]
    fn byte_formatting_is_readable() {
        assert_eq!(TorrentRow::human_bytes(0), "0 B");
        assert_eq!(TorrentRow::human_bytes(512), "512 B");
        assert_eq!(TorrentRow::human_bytes(1024), "1.0 KB");
        assert_eq!(TorrentRow::human_bytes(1536), "1.5 KB");
        assert_eq!(TorrentRow::human_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(TorrentRow::human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn tooltip_includes_the_reason_when_present() {
        let mut r = row(1, "x");
        assert!(!r.tooltip().contains('('));
        r.reason = Some("no seeds".into());
        assert!(r.tooltip().contains("no seeds"));
    }

    #[test]
    fn the_state_cell_carries_the_reason() {
        let mut r = row(1, "x");
        assert_eq!(r.state_text(), "downloading");
        r.reason = Some("no seeds".into());
        assert_eq!(r.state_text(), "downloading: no seeds");
        r.reason = Some(String::new());
        assert_eq!(r.state_text(), "downloading");
        r.state = UiState::Metadata;
        r.reason = Some("waiting for metadata".into());
        assert_eq!(r.state_text(), "waiting for metadata");
    }

    #[test]
    fn rates_are_blank_when_idle_and_per_second_otherwise() {
        assert_eq!(TorrentRow::human_rate(0), "");
        assert_eq!(TorrentRow::human_rate(1536), "1.5 KB/s");
    }

    #[test]
    fn size_is_blank_until_known() {
        let mut r = row(1, "x");
        assert_eq!(r.size_text(), "1.0 KB");
        r.total_length = 0;
        assert_eq!(r.size_text(), "");
    }

    #[test]
    fn eta_comes_from_the_remaining_bytes_and_the_rate() {
        let mut r = row(1, "x");
        r.total_length = 1000 * 1024;
        r.fraction = 0.5;
        r.download_rate = 1024;
        // 500 KiB left at 1 KiB/s.
        assert_eq!(r.eta_secs(), Some(Some(500)));
        assert_eq!(r.eta_text(), "8m 20s");
        r.download_rate = 0;
        assert_eq!(r.eta_text(), "\u{221e}");
        r.state = UiState::Seeding;
        assert_eq!(r.eta_text(), "");
        r.state = UiState::Downloading;
        r.total_length = 0;
        assert_eq!(r.eta_text(), "");
    }

    #[test]
    fn durations_use_their_two_largest_units() {
        assert_eq!(human_duration(0), "0s");
        assert_eq!(human_duration(59), "59s");
        assert_eq!(human_duration(65), "1m 05s");
        assert_eq!(human_duration(3 * 3600 + 12 * 60 + 9), "3h 12m");
        assert_eq!(human_duration(2 * 86400 + 4 * 3600), "2d 4h");
        assert_eq!(human_duration(200 * 86400), "\u{221e}");
    }

    #[test]
    fn idle_states_are_the_ones_the_user_parked() {
        assert!(UiState::Paused.is_idle());
        assert!(UiState::Queued.is_idle());
        assert!(UiState::Stopped.is_idle());
        assert!(!UiState::Downloading.is_idle());
        assert!(!UiState::Error.is_idle());
    }

    #[test]
    fn totals_sum_rates_and_peers() {
        let vm = ViewModel {
            torrents: vec![row(1, "a"), row(2, "b")],
            ..Default::default()
        };
        let (down, up, peers) = vm.totals();
        assert_eq!(down, 2048);
        assert_eq!(up, 1024);
        assert_eq!(peers, 6);
    }

    #[test]
    fn states_classify_correctly() {
        assert!(UiState::Downloading.is_active());
        assert!(UiState::Seeding.is_active());
        assert!(!UiState::Paused.is_active());
        assert!(UiState::Error.is_problem());
        assert!(!UiState::Checking.is_problem());
    }

    #[test]
    fn rate_tracker_computes_per_second_rates() {
        let mut rt = RateTracker::default();
        // First sample has no previous value, so rates are from zero.
        let rates = rt.sample(&[(1, 1000, 500)], 2.0);
        assert_eq!(rates.get(&1), Some(&(500, 250)));

        // Second sample measures the delta.
        let rates = rt.sample(&[(1, 3000, 1000)], 2.0);
        assert_eq!(rates.get(&1), Some(&(1000, 250)));
    }

    #[test]
    fn rate_tracker_ignores_a_zero_elapsed() {
        let mut rt = RateTracker::default();
        assert!(rt.sample(&[(1, 1000, 0)], 0.0).is_empty());
    }

    #[test]
    fn forgetting_a_torrent_drops_its_rate() {
        let mut rt = RateTracker::default();
        rt.sample(&[(1, 1000, 0)], 1.0);
        rt.forget(1);
        // The next sample starts from zero again.
        let rates = rt.sample(&[(1, 2000, 0)], 1.0);
        assert_eq!(rates.get(&1), Some(&(2000, 0)));
    }

    #[test]
    fn a_view_model_finds_a_row_by_id() {
        let vm = ViewModel {
            torrents: vec![row(1, "a"), row(2, "b")],
            ..Default::default()
        };
        assert_eq!(vm.row(2).map(|r| r.name.as_str()), Some("b"));
        assert!(vm.row(9).is_none());
        assert!(!vm.is_empty());
    }
}
