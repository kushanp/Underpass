//! Underpass: a minimal-footprint BitTorrent client for Windows.
//!
//! The process is organised around the thread model the spec fixes (NFR-13):
//! the UI thread runs the window, and one engine thread owns the database,
//! the disk, and every torrent. They meet only through two channels, so
//! neither side ever touches the other's state (FR-42, D-10).
//!
//! The store is created *on* the engine thread, which sidesteps the fact that
//! a rusqlite connection is not `Send` and keeps all database work in one
//! place. The UI thread does no I/O at all: it renders snapshots and emits
//! commands (C-2, NFR-12).
//!
//! The executable uses the Windows GUI subsystem, so opening it does not
//! create a console window.

#![windows_subsystem = "windows"]

mod host;

fn main() {
    host::run();
}
