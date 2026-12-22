//! Piece orders (strategies): the hook for a piece-picking algorithm.
//!
//! The selector compares candidate pieces by one key (see `Selector::
//! rarest_missing_from`). A strategy supplies one term of it, the *rank*:
//! lower is sooner, and pieces that rank the same fall through to the terms
//! after it (started before fresh, then rarer, then the tie-break). A
//! strategy therefore only says what it cares about, and file priorities,
//! rarity and the random options keep working under it.
//!
//! # Adding an algorithm
//!
//! 1. Write a type that implements [`PieceStrategy`]: `rank` is called for
//!    every candidate piece on every request, so keep it O(1); precompute in
//!    the factory if the rank depends on the torrent's layout.
//! 2. Write a [`StrategyFactory`] for it: a stable `id` (saved in the
//!    settings), a `name` for the settings dialog, and `build`, which is
//!    given the torrent's layout and the picking settings.
//! 3. Register the factory: add it to [`builtin`] for a built-in order, or
//!    put it in `Registrar::piece_strategies` from a plugin's `init`. Either
//!    way it appears in Settings > Piece picking.

use std::sync::Arc;
use underpass_core::picking::{ORDER_RAREST, ORDER_SEQUENTIAL};
use underpass_core::PickerSettings;

/// What a factory is told about the torrent it builds a strategy for.
#[derive(Debug, Clone, Copy)]
pub struct TorrentLayout<'a> {
    pub piece_count: u32,
    pub piece_length: u32,
    pub total_length: u64,
    /// Each file's `(offset, length)` in bytes, in torrent order. Empty for a
    /// magnet whose metadata has not arrived.
    pub files: &'a [(u64, u64)],
}

/// What the selector knows about one candidate piece when it asks for a rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PieceView {
    pub piece: u32,
    /// How many peers are known to hold it: exact or estimated, depending on
    /// the settings.
    pub availability: u32,
    /// A block of it is already requested or received.
    pub started: bool,
    /// Pieces held and verified so far, and the torrent's piece count.
    pub have_count: u32,
    pub piece_count: u32,
}

/// A piece order. See the module docs.
pub trait PieceStrategy: Send + Sync {
    /// The piece's rank: lower is sooner. Only the comparison matters.
    fn rank(&self, view: &PieceView) -> i64;

    /// True when every piece ranks the same, which lets the selector skip
    /// scanning fresh pieces while a started one is available.
    fn is_uniform(&self) -> bool {
        false
    }
}

/// Builds a [`PieceStrategy`] for one torrent. See the module docs.
pub trait StrategyFactory: Send + Sync {
    /// Saved in the settings: never change it once released.
    fn id(&self) -> &str;
    /// Shown in the settings dialog.
    fn name(&self) -> &str;
    fn build(&self, layout: &TorrentLayout<'_>, settings: &PickerSettings) -> Arc<dyn PieceStrategy>;
}

/// Rarest first: every piece ranks the same, so availability decides.
#[derive(Debug, Clone, Copy, Default)]
pub struct RarestFirst;

impl PieceStrategy for RarestFirst {
    fn rank(&self, _view: &PieceView) -> i64 {
        0
    }

    fn is_uniform(&self) -> bool {
        true
    }
}

/// From the start of the torrent, a window of pieces at a time. Within a
/// window the rarest piece goes first, so the swarm is still served; a
/// window of 1 is strictly in order.
#[derive(Debug, Clone, Copy)]
pub struct Sequential {
    pub window: u32,
}

impl PieceStrategy for Sequential {
    fn rank(&self, view: &PieceView) -> i64 {
        i64::from(view.piece / self.window.max(1))
    }
}

struct RarestFactory;

impl StrategyFactory for RarestFactory {
    fn id(&self) -> &str {
        ORDER_RAREST
    }
    fn name(&self) -> &str {
        "Rarest first"
    }
    fn build(&self, _: &TorrentLayout<'_>, _: &PickerSettings) -> Arc<dyn PieceStrategy> {
        Arc::new(RarestFirst)
    }
}

struct SequentialFactory;

impl StrategyFactory for SequentialFactory {
    fn id(&self) -> &str {
        ORDER_SEQUENTIAL
    }
    fn name(&self) -> &str {
        "Sequential"
    }
    fn build(&self, _: &TorrentLayout<'_>, settings: &PickerSettings) -> Arc<dyn PieceStrategy> {
        Arc::new(Sequential {
            window: settings.sequential_window.max(1),
        })
    }
}

/// The pieces at both ends of every wanted, non-empty file: 1% of the
/// file's length at each end, and at least one piece. Sorted, without
/// duplicates. These are what "first and last pieces first" boosts.
pub fn first_last_pieces(piece_length: u32, files: &[(u64, u64)], wanted: impl Fn(usize) -> bool) -> Vec<u32> {
    let piece_length = u64::from(piece_length.max(1));
    let mut pieces = Vec::new();
    for (i, &(offset, length)) in files.iter().enumerate() {
        if length == 0 || !wanted(i) {
            continue;
        }
        let first = offset / piece_length;
        let last = (offset + length - 1) / piece_length;
        let span = (length / 100).max(1);
        let head_end = (offset + span - 1) / piece_length;
        let tail_start = (offset + length - span) / piece_length;
        pieces.extend((first..=head_end.min(last)).map(|p| p as u32));
        pieces.extend((tail_start.max(first)..=last).map(|p| p as u32));
    }
    pieces.sort_unstable();
    pieces.dedup();
    pieces
}

/// The built-in piece orders, rarest first first, which is the default.
pub fn builtin() -> Vec<Arc<dyn StrategyFactory>> {
    vec![Arc::new(RarestFactory), Arc::new(SequentialFactory)]
}

/// The factory with this id, or `None`.
pub fn find<'a>(factories: &'a [Arc<dyn StrategyFactory>], id: &str) -> Option<&'a Arc<dyn StrategyFactory>> {
    factories.iter().find(|f| f.id() == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(piece: u32) -> PieceView {
        PieceView {
            piece,
            availability: 0,
            started: false,
            have_count: 0,
            piece_count: 100,
        }
    }

    #[test]
    fn sequential_ranks_by_window() {
        let s = Sequential { window: 8 };
        assert_eq!(s.rank(&view(0)), s.rank(&view(7)));
        assert!(s.rank(&view(7)) < s.rank(&view(8)));
        let strict = Sequential { window: 1 };
        assert!(strict.rank(&view(3)) < strict.rank(&view(4)));
    }

    #[test]
    fn first_and_last_pieces_cover_both_ends_of_each_wanted_file() {
        // 100-byte pieces. File a: 0..1000 (pieces 0-9); b: 1000..1050
        // (piece 10, skipped); c: 1050..201050, so 1% is 2000 bytes, about
        // 20 pieces at each end.
        let files = [(0, 1000), (1000, 50), (1050, 200_000), (201_050, 0)];
        let pieces = first_last_pieces(100, &files, |i| i != 1);
        assert!(pieces.starts_with(&[0, 9, 10, 11]), "{pieces:?}");
        assert!(pieces.contains(&30) && !pieces.contains(&31), "c's head is 1% long");
        assert!(pieces.contains(&2010) && pieces.contains(&1990) && !pieces.contains(&1989));
        // Piece 10 is in the list because c starts in it, not because of b.
        let only_b = first_last_pieces(100, &files, |i| i == 1);
        assert_eq!(only_b, [10]);
        assert!(first_last_pieces(100, &files, |_| false).is_empty());
    }

    #[test]
    fn the_builtins_are_found_by_their_saved_ids() {
        let all = builtin();
        assert_eq!(all[0].id(), ORDER_RAREST, "the default comes first");
        assert!(find(&all, ORDER_SEQUENTIAL).is_some());
        assert!(find(&all, "nope").is_none());
        let layout = TorrentLayout {
            piece_count: 10,
            piece_length: 16_384,
            total_length: 163_840,
            files: &[],
        };
        assert!(all[0].build(&layout, &PickerSettings::default()).is_uniform());
    }
}
