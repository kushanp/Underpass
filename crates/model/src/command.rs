use std::{
    net::SocketAddr,
    sync::{Arc, Condvar, Mutex},
};

use underpass_core::{EncryptionMode, FilePriority, Torrent, TorrentPriority};

/// Which colours the window uses.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ThemeChoice {
    /// Follow the Windows app colour preference.
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    /// Display order.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// The name used in the settings table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s.trim())
    }
}

/// What the window's own buttons do (FR-48).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBehaviour {
    /// Closing hides the window in the notification area; otherwise it exits.
    pub close_to_tray: bool,
    /// Minimising hides it there too; otherwise it stays on the taskbar.
    pub minimise_to_tray: bool,
}

impl Default for WindowBehaviour {
    fn default() -> Self {
        Self { close_to_tray: true, minimise_to_tray: true }
    }
}

/// Where the window is, in screen pixels: its size and position when not
/// maximised, and the display scaling they were measured at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub dpi: i32,
    pub maximised: bool,
}

impl WindowPlacement {
    /// The text it is stored as: `x,y,width,height,dpi,maximised`.
    pub fn to_text(self) -> String {
        let Self { x, y, width, height, dpi, maximised } = self;
        format!("{x},{y},{width},{height},{dpi},{}", i32::from(maximised))
    }

    /// Read [`Self::to_text`] back; `None` for anything else.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<i32> = text.split(',').map(|n| n.trim().parse().ok()).collect::<Option<_>>()?;
        let [x, y, width, height, dpi, maximised @ (0 | 1)] = parts[..] else {
            return None;
        };
        (width > 0 && height > 0 && dpi > 0).then_some(Self { x, y, width, height, dpi, maximised: maximised == 1 })
    }
}

/// Whether Windows starts Underpass when the user signs in. It is kept in
/// the registry, by the window, and is no part of [`Settings`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum StartWithWindows {
    #[default]
    Off,
    Window,
    /// Hidden in the notification area.
    Tray,
}

impl StartWithWindows {
    /// Display order.
    pub const ALL: [Self; 3] = [Self::Off, Self::Window, Self::Tray];
}

/// The settings the settings dialog edits (FR-55, FR-56). The engine
/// publishes the saved values and the dialog sends back a whole edited set.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The folder every add saves into; `None` suggests the last one used.
    pub default_download_dir: Option<String>,
    /// The limits every torrent shares, in bytes per second; `None` is no
    /// limit (FR-9).
    pub download_limit: Option<u64>,
    pub upload_limit: Option<u64>,
    /// When torrents without limits of their own stop seeding (FR-10).
    pub seeding: underpass_core::SeedDefaults,
    pub encryption: EncryptionMode,
    /// The port peers connect to. A change applies at the next start.
    pub listen_port: u16,
    /// The most peer connections across every torrent.
    pub max_connections: u32,
    /// Whether the loopback RPC server runs. A change applies at the next
    /// start, as do the port and a new token.
    pub rpc_enabled: bool,
    pub rpc_port: u16,
    /// Whether an RPC token has been made. Only its hash is kept, so the
    /// token itself cannot be shown again (FR-58).
    pub rpc_token_set: bool,
    pub theme: ThemeChoice,
    pub window: WindowBehaviour,
    /// The units sizes and speeds are shown in.
    pub units: crate::Units,
    /// How pieces are picked (PLAN-picking.md).
    pub picking: underpass_core::PickerSettings,
    /// The piece orders there are to choose from: the built-in ones and any
    /// a plugin registered. Read-only: the dialog lists it.
    pub orders: Vec<underpass_core::OrderChoice>,
    /// The advanced values: buffers, limits, intervals ([`underpass_core::tuning`]).
    pub tuning: underpass_core::Tuning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentSource {
    File(String),
    Url(String),
    Magnet(String),
}

#[derive(Debug, Default, Clone)]
/// The engine fills this once, and the dialog polls it until it closes.
pub struct TorrentPreview(Arc<Mutex<PreviewState>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTorrent {
    pub torrent: Arc<Torrent>,
    pub peers: Arc<[SocketAddr]>,
    /// The folder a plugin's rule picked for this torrent's content, which
    /// the add dialog offers in place of its usual suggestion.
    pub suggested_dir: Option<String>,
}

type PreviewResult = Result<PreparedTorrent, String>;

#[derive(Debug, Default)]
enum PreviewState {
    #[default]
    Pending,
    Ready(PreviewResult),
    Closed,
}

impl PartialEq for TorrentPreview {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl TorrentPreview {
    pub fn pending(&self) -> bool {
        matches!(*self.0.lock().unwrap(), PreviewState::Pending)
    }

    pub fn finish(&self, result: PreviewResult) {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, PreviewState::Pending) {
            *state = PreviewState::Ready(result);
        }
    }

    pub fn result(&self) -> Option<PreviewResult> {
        match &*self.0.lock().unwrap() {
            PreviewState::Ready(result) => Some(result.clone()),
            _ => None,
        }
    }

    pub fn close(&self) {
        *self.0.lock().unwrap() = PreviewState::Closed;
    }
}

/// An answer the engine gives to one command: the sender waits on it.
pub struct Reply<T>(Arc<(Mutex<Option<T>>, Condvar)>);

impl<T> Default for Reply<T> {
    fn default() -> Self {
        Self(Arc::new((Mutex::new(None), Condvar::new())))
    }
}

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> PartialEq for Reply<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> std::fmt::Debug for Reply<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reply")
    }
}

impl<T> Reply<T> {
    /// Answer. A second answer replaces the first.
    pub fn send(&self, value: T) {
        let (slot, ready) = &*self.0;
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
        ready.notify_all();
    }

    /// Wait up to `timeout` for the answer.
    pub fn wait(&self, timeout: std::time::Duration) -> Option<T> {
        let (slot, ready) = &*self.0;
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = ready
            .wait_timeout_while(guard, timeout, |v| v.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    }
}

/// A new RPC token: the text the user copies, and the hash that is saved.
#[derive(Clone, PartialEq, Eq)]
pub struct NewToken {
    pub plaintext: String,
    pub stored_hex: String,
}

impl std::fmt::Debug for NewToken {
    // The token itself never reaches a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewToken")
    }
}

/// A message from the UI thread to the engine (FR-39).
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    PreviewTorrent {
        source: TorrentSource,
        preview: TorrentPreview,
    },
    AddReviewedTorrent {
        prepared: PreparedTorrent,
        download_dir: String,
        start: bool,
        priorities: Vec<FilePriority>,
        priority: TorrentPriority,
    },
    SetTorrentPriority { id: i64, priority: TorrentPriority },
    /// Set what one torrent picks differently from the global piece-picking
    /// settings; an empty override follows them all (PLAN-picking.md).
    SetTorrentPicking { id: i64, picking: underpass_core::TorrentPicking },
    /// Want one piece within `within_ms` from now, or drop its deadline
    /// (`None`). For a player reading while it downloads (RPC).
    SetPieceDeadline { id: i64, piece: u32, within_ms: Option<u64> },
    SetFilePriority { id: i64, file: usize, priority: FilePriority },
    SetFilePriorities { id: i64, files: Vec<usize>, priority: FilePriority },
    /// Add a `.torrent` from a path, with the folder the user chose for its
    /// data when the add flow asked for one (FR-1, FR-5).
    AddTorrent {
        path: String,
        download_dir: Option<String>,
    },
    /// Fetch a torrent file from an HTTP(S) URL.
    AddTorrentUrl { url: String, download_dir: Option<String> },
    /// Add a magnet link, with the folder the user chose (FR-2, FR-5).
    AddMagnet {
        uri: String,
        download_dir: Option<String>,
    },
    Start(i64),
    Pause(i64),
    StartAll,
    PauseAll,
    /// Remove a torrent, optionally deleting its data (FR-6, FR-49).
    Remove { id: i64, delete_data: bool },
    /// Re-verify a torrent's data (FR-7).
    Reverify(i64),
    SetLocation { id: i64, dir: String },
    /// Set one torrent's speed limits in bytes per second, `None` for none,
    /// and when it stops seeding (FR-9, FR-10).
    SetLimits {
        id: i64,
        seeding: underpass_core::SeedLimits,
        download: Option<u64>,
        upload: Option<u64>,
    },
    /// Set one torrent's speed limits in bytes per second, leaving its seeding
    /// limits alone; `None` is no limit (FR-9).
    SetSpeedLimits {
        id: i64,
        download: Option<u64>,
        upload: Option<u64>,
    },
    /// Replace one torrent's trackers, each a URL and its tier (FR-72).
    SetTrackers { id: i64, trackers: underpass_core::TrackerList },
    /// Set the limits every torrent shares, in bytes per second; `None` is
    /// no limit (FR-9).
    SetGlobalLimits {
        download: Option<u64>,
        upload: Option<u64>,
    },
    /// The user chose Exit from the tray or the Exit button (FR-48).
    ExitRequested,
    /// Look for a newer release now (FR-71).
    CheckForUpdates,
    /// Look once a week, or stop.
    SetWeeklyUpdateCheck(bool),
    /// The window was moved or sized: store where it is for the next start.
    SetWindowPlacement(WindowPlacement),
    /// Set the default folder for new torrents. `None` restores the usual
    /// folder suggestion in the add dialog (FR-5).
    SetDefaultDownloadDir(Option<String>),
    /// Choose how peer connections use protocol encryption. It applies to
    /// connections made from now on.
    SetEncryption(EncryptionMode),
    /// Save and apply what the settings dialog holds (FR-56). The dialog has
    /// validated it. `rpc_token_hash` is the stored form of a token made in
    /// the dialog, which replaces the saved one.
    ApplySettings {
        /// Boxed: the settings are the largest payload any command carries.
        settings: Box<Settings>,
        rpc_token_hash: Option<String>,
    },
    /// Make a new RPC token for the settings dialog to show (FR-58). The
    /// answer is `None` when the system's random source failed. Nothing is
    /// saved until the dialog sends `ApplySettings` with its hash.
    NewRpcToken { reply: Reply<Option<NewToken>> },
    PluginAction { plugin:String, command:String, torrent:Option<i64> },
    SetPluginEnabled { plugin:String, enabled:bool },
    SetPluginSetting { plugin:String,key:String,value:String },
}


/// Where the window sends its [`Command`]s: the engine's inbox
/// (PLAN-architecture.md A2). A closure rather than a channel, so the engine
/// can wrap each command in its own event type and wait on one queue.
#[derive(Clone)]
pub struct CommandSender(std::sync::Arc<dyn Fn(Command) -> bool + Send + Sync>);

impl CommandSender {
    /// `send` returns false when the engine is gone.
    pub fn new(send: impl Fn(Command) -> bool + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(send))
    }

    /// Send a command. `Err` means the engine has stopped.
    #[allow(clippy::result_unit_err)]
    pub fn send(&self, command: Command) -> Result<(), ()> {
        if (self.0)(command) {
            Ok(())
        } else {
            Err(())
        }
    }
}

impl From<std::sync::mpsc::Sender<Command>> for CommandSender {
    fn from(tx: std::sync::mpsc::Sender<Command>) -> Self {
        Self::new(move |command| tx.send(command).is_ok())
    }
}

impl std::fmt::Debug for CommandSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommandSender")
    }
}
