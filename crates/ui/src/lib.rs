//! The user interface: a view model, the native Win32 window, and the modal
//! dialogs it needs (FR-36 to FR-54, C-2).
//!
//! The split matters. [`model`] is pure data with no platform dependency, so
//! the engine can build snapshots and the tests can assert on them without a
//! window. This crate holds the project's Win32 `unsafe` (NFR-45): every block
//! carries a `// SAFETY:` line, `unsafe_op_in_unsafe_fn` is denied so an
//! `unsafe fn` gets no blanket permission, and a function is `unsafe` only
//! when its caller has something to uphold. A dialog's state sits behind a
//! `RefCell` reached through `dialog::Modal`; the main window's is reached
//! through a pointer type only `window::state_of` can make.

#![deny(unsafe_op_in_unsafe_fn)]

mod about_dialog;
mod add_dialog;
mod details_list;
pub mod dialog;
mod dialog_button;
mod file_tree;
mod icons;
mod limits_dialog;
pub mod piece_map;
mod picker;
mod advanced_dialog;
mod behaviour_dialog;
mod picking_dialog;
mod plugin_settings;
mod settings_dialog;
mod speed_graph;
mod startup;
mod theme;
mod tracker_dialog;
pub mod window;

pub use dialog::{
    choose_torrent_file, default_download_dir, prompt_for_download_dir, prompt_for_folder,
    prompt_for_magnet, DialogResult,
};
/// The view model and the input helpers live in `underpass-model`; these
/// keep the window's own paths to them.
pub use underpass_model::{input, view as model};
pub use underpass_model::{Command, Notice, RateTracker, StatusBar, TorrentRow, UiState, ViewModel};
pub use piece_map::{CellState, CELL_GAP, MAP_HEIGHT};
pub use window::{forward_to_running, run, show_startup_error};
