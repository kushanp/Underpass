//! Core domain types shared by every crate: bencode, torrent parsing, magnet
//! links, path sanitisation, peer addressing, Local Service Discovery, and
//! piece/file arithmetic.
//!
//! This crate performs no I/O and holds no `unsafe`. It is the vocabulary the
//! rest of the client is written in.
#![forbid(unsafe_code)]

pub mod bencode;
pub mod lsd;
pub mod magnet;
pub mod netaddr;
pub mod picking;
pub mod peer_addr;
pub mod sanitize;
pub mod seeding;
pub mod torrent;
pub mod trackers;
pub mod tuning;

pub use trackers::TrackerList;
pub use peer_addr::{PeerAddr, PeerSource};
pub use sanitize::SafePath;
pub use seeding::{SeedDefaults, SeedLimit, SeedLimits};
pub use torrent::{parse_torrent, Compat, FileEntry, Magnet, Torrent, TorrentError};

/// Per-torrent state (FR-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentState {
    /// Magnet added; waiting for metadata (FR-2).
    Metadata,
    /// Hashing existing data (FR-7).
    Checking,
    Downloading,
    Seeding,
    Paused,
    /// Waiting for a peer or disk slot.
    Queued,
    /// Stopped because of an error; see the reason string.
    Error,
    /// Finished and stopped by the user.
    Stopped,
    /// Finished; seeding under a ratio or time limit.
    Done,
}

impl TorrentState {
    pub fn as_str(self) -> &'static str {
        match self {
            TorrentState::Metadata => "metadata",
            TorrentState::Checking => "checking",
            TorrentState::Downloading => "downloading",
            TorrentState::Seeding => "seeding",
            TorrentState::Paused => "paused",
            TorrentState::Queued => "queued",
            TorrentState::Error => "error",
            TorrentState::Stopped => "stopped",
            TorrentState::Done => "done",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "metadata" => TorrentState::Metadata,
            "checking" => TorrentState::Checking,
            "downloading" => TorrentState::Downloading,
            "seeding" => TorrentState::Seeding,
            "paused" => TorrentState::Paused,
            "queued" => TorrentState::Queued,
            "error" => TorrentState::Error,
            "stopped" => TorrentState::Stopped,
            "done" => TorrentState::Done,
            _ => return None,
        })
    }

    /// True when the client should be sending or receiving pieces.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            TorrentState::Downloading | TorrentState::Seeding | TorrentState::Done
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_names_round_trip() {
        for s in [
            TorrentState::Metadata,
            TorrentState::Checking,
            TorrentState::Downloading,
            TorrentState::Seeding,
            TorrentState::Paused,
            TorrentState::Queued,
            TorrentState::Error,
            TorrentState::Stopped,
            TorrentState::Done,
        ] {
            assert_eq!(TorrentState::parse(s.as_str()), Some(s));
        }
        assert_eq!(TorrentState::parse("nonsense"), None);
    }
}


pub mod options;
pub use options::{EncryptionMode, FilePriority, TorrentPriority};
pub use tuning::{Tunable, Tuning};
pub use picking::{OrderChoice, PickerSettings, TorrentPicking};
