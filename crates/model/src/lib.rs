//! The boundary between the window and the engine (FR-42): the commands the
//! window sends, the view model the engine publishes, and the helpers both
//! read input with. The host depends on this crate, not on `underpass-ui`,
//! except to start the window.

#![forbid(unsafe_code)]

pub mod command;
pub mod input;
pub mod snapshot;
pub mod units;
pub mod view;

pub use command::{Command, CommandSender, NewToken, PreparedTorrent, Reply, Settings, StartWithWindows, ThemeChoice, TorrentPreview, TorrentSource, WindowBehaviour, WindowPlacement};
pub use units::{SizeUnits, SpeedUnits, Units};
pub use view::{Notice, RateTracker, StatusBar, TorrentRow, UiState, ViewModel};
