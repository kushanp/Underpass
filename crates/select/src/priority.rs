//! File and piece prioritisation (FR-12).
//!
//! The selector decides *which piece to ask for next*. Historically that was
//! rarity alone, which is right for throughput and wrong for a user who wants
//! one file first. This module is where a rule about files turns into a rule
//! about pieces, without the selector knowing anything about files at all.
//!
//! The split matters. Pieces are the unit of the protocol, files are a
//! user-facing concept, and a torrent's files cut across pieces arbitrarily: a
//! piece can hold the tail of one file and the head of another. So the rule is
//! evaluated per piece, over the files that piece intersects, and the result
//! collapses to one number the selector can compare.
//!
//! Two properties are deliberate:
//!
//! - Ranking orders the wanted pieces. The selector applies the download
//!   mask independently, so a policy cannot schedule an excluded piece.
//! - **Rarity still decides ties.** A rule that ranks every file equally is
//!   indistinguishable from having no rule, so the selector applies the rule
//!   first and falls back to availability. A rule that forgets about a piece
//!   therefore degrades to today's behaviour rather than stalling the torrent.

/// How badly a piece is wanted, relative to the others.
///
/// Lower is sooner. The range is deliberately open: a rule may return any
/// `i64`, and only the comparison matters. Ties fall back to rarity.
pub type Priority = i64;

/// The default ranking, which expresses no preference at all.
///
/// Returning a constant means every piece ranks equally, so the selector's
/// rarest-first choice is untouched. This is the shipped default: the
/// architecture exists, and no rule is enabled yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoPreference;

impl PiecePriority for NoPreference {
    fn priority(&self, _piece: u32) -> Priority {
        0
    }

    fn is_uniform(&self) -> bool {
        true
    }
}

/// A rule that ranks pieces from a precomputed table.
///
/// This is the form a real rule takes. Computing a ranking by walking every file
/// for every piece would be O(pieces x files) per request, so a rule that can
/// see the whole torrent builds the table once and this evaluates in O(1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Precomputed {
    rank: Vec<Priority>,
}

impl Precomputed {
    /// Build from one ranking per piece, indexed by piece.
    pub fn new(rank: Vec<Priority>) -> Self {
        Self { rank }
    }

    /// Build from a per-piece score by a key, ordering ascending.
    ///
    /// This is the shape most rules reduce to: score every piece, sort by the
    /// score, and the sort position is the priority. A small file scores low and
    /// so lands early.
    pub fn from_scores(scores: &[u64]) -> Self {
        let mut order: Vec<u32> = (0..scores.len() as u32).collect();
        order.sort_by_key(|p| (scores.get(*p as usize).copied().unwrap_or(u64::MAX), *p));
        let mut rank = vec![0 as Priority; scores.len()];
        for (position, piece) in order.into_iter().enumerate() {
            rank[piece as usize] = position as Priority;
        }
        Self { rank }
    }

    pub fn len(&self) -> usize {
        self.rank.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rank.is_empty()
    }
}

impl PiecePriority for Precomputed {
    fn priority(&self, piece: u32) -> Priority {
        // A piece past the end of the table ranks last rather than panicking: a
        // rule built from a stale torrent must not be able to stop the download.
        self.rank
            .get(piece as usize)
            .copied()
            .unwrap_or(i64::MAX)
    }
}

/// A rule that ranks a piece by the smallest thing it contains.
///
/// Concretely: with file lengths as the score, this is smallest-file-first. The
/// same shape gives largest-first by inverting the score, and it gives
/// "file named X first" by scoring that file at zero and everything else above.
/// Those are the rules this architecture is meant to carry, none of which are
/// enabled yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ByFileLength {
    /// Per-piece score: the length of the smallest file the piece touches.
    score: Vec<u64>,
}

impl ByFileLength {
    /// Build from a per-piece score, as [`Precomputed::from_scores`] does.
    pub fn new(score: Vec<u64>) -> Self {
        Self { score }
    }
}

impl PiecePriority for ByFileLength {
    fn priority(&self, piece: u32) -> Priority {
        self.score
            .get(piece as usize)
            .copied()
            .unwrap_or(u64::MAX) as Priority
    }
}

/// How a rule scores a piece.
///
/// Implemented by the rule types here and by anything a caller wants to supply.
/// A blanket implementation covers function pointers and closures, so a rule can
/// be a plain `fn` or a lambda without wrapping it in a struct first.
pub trait PiecePriority {
    /// File priority takes precedence over the piece policy within that tier.
    fn tier(&self, _piece: u32) -> i8 {
        0
    }

    /// Ranks between the file tier and the piece order: -1 for a piece to
    /// fetch early within its tier (a file's first or last piece), else 0.
    fn boost(&self, _piece: u32) -> i8 {
        0
    }

    /// The piece's ranking, lower meaning sooner.
    fn priority(&self, piece: u32) -> Priority;

    /// The piece's ranking given what the selector knows about it, for a
    /// rule that also looks at availability or progress (a strategy). The
    /// default ranks by index alone.
    fn rank(&self, view: &crate::strategy::PieceView) -> Priority {
        self.priority(view.piece)
    }

    /// True when every piece ranks the same, so the selector may skip
    /// comparing ranks. A rule that cannot promise this keeps the default.
    fn is_uniform(&self) -> bool {
        false
    }
}

impl<F> PiecePriority for F
where
    F: Fn(u32) -> Priority,
{
    fn priority(&self, piece: u32) -> Priority {
        self(piece)
    }
}

/// A torrent's files in the form the rules consume: `(offset, length)`.
///
/// The selector does not depend on `underpass-disk`, so a rule is given geometry as
/// plain numbers rather than a `Geometry`. That keeps the rule layer free of
/// the disk layer and makes these helpers testable without a torrent on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileLayout {
    spans: Vec<(u64, u64)>,
}

impl FileLayout {
    /// Build from `(offset, length)` pairs, ascending by offset.
    pub fn new(spans: Vec<(u64, u64)>) -> Self {
        Self { spans }
    }

    /// Build from a torrent's piece length and its files.
    pub fn from_torrent(piece_length: u32, files: &[(u64, u64)]) -> Self {
        let _ = piece_length;
        let mut spans = files.to_vec();
        spans.sort_unstable();
        Self { spans }
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// Score every piece by the length of the smallest file it touches.
    ///
    /// This is the smallest-file-first rule, provided as a worked example of the
    /// architecture rather than enabled anywhere (FR-12). A piece that touches
    /// several files scores the smallest of them, because finishing that file is
    /// what the user is waiting for; a piece with no file scores `u64::MAX` so it
    /// sorts last rather than first.
    pub fn score_by_smallest_file(&self, piece_length: u32, piece_count: u32) -> Vec<u64> {
        let mut out = Vec::with_capacity(piece_count as usize);
        for piece in 0..piece_count {
            let start = u64::from(piece) * u64::from(piece_length);
            let end = start + u64::from(piece_length);
            let mut smallest = u64::MAX;
            for (offset, length) in &self.spans {
                let f_start = *offset;
                let f_end = offset.saturating_add(*length);
                // Half-open overlap, so a file ending exactly where the piece
                // begins does not count as touched.
                if f_start < end && f_end > start && *length < smallest {
                    smallest = *length;
                }
            }
            out.push(smallest);
        }
        out
    }

    /// Score every piece by the length of the largest file it touches, which is
    /// the largest-file-first rule built from the same geometry.
    pub fn score_by_largest_file(&self, piece_length: u32, piece_count: u32) -> Vec<u64> {
        let mut out = Vec::with_capacity(piece_count as usize);
        for piece in 0..piece_count {
            let start = u64::from(piece) * u64::from(piece_length);
            let end = start + u64::from(piece_length);
            let mut largest = 0u64;
            for (offset, length) in &self.spans {
                let f_start = *offset;
                let f_end = offset.saturating_add(*length);
                if f_start < end && f_end > start {
                    largest = largest.max(*length);
                }
            }
            out.push(largest);
        }
        out
    }
}

/// One file's completion, as the UI shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileProgress {
    /// The file's index within the torrent.
    pub index: u32,
    /// Bytes held, counting a piece once even when the piece straddles the file's
    /// edge. This over-counts a straddling piece's shared boundary bytes, which
    /// is the price of deriving per-file progress from piece state alone; the
    /// alternative is per-file hashes, which the protocol does not carry.
    pub held_bytes: u64,
    /// The file's length.
    pub total_bytes: u64,
}

impl FileProgress {
    /// Completion as a percentage, 0 to 100.
    ///
    /// Clamped, because a straddling piece is credited to every file it touches
    /// and the raw ratio can exceed 1. A progress column reading 200% would look
    /// like a bug rather than the known over-count.
    pub fn percent(&self) -> u32 {
        if self.total_bytes == 0 {
            return 100;
        }
        let raw = ((self.held_bytes as u128 * 100) / self.total_bytes as u128) as u32;
        raw.min(100)
    }

    pub fn is_complete(&self) -> bool {
        self.held_bytes >= self.total_bytes
    }
}

/// Per-file progress for every file in a torrent.
///
/// This is a pure derivation from piece state and file layout: a file is as far
/// along as the pieces covering it. No new tracking is needed, which is why it
/// can be recomputed whenever the UI asks rather than maintained incrementally
/// (FR-53).
pub fn file_progress(
    files: &[(u64, u64)],
    piece_length: u32,
    have: &[bool],
) -> Vec<FileProgress> {
    let mut out = Vec::with_capacity(files.len());
    for (index, (offset, length)) in files.iter().enumerate() {
        let start = *offset;
        let end = offset.saturating_add(*length);
        let mut held = 0u64;
        let mut piece = (start / u64::from(piece_length)) as u32;
        let last = (end.saturating_sub(1) / u64::from(piece_length)) as u32;
        while piece <= last {
            if have.get(piece as usize).copied().unwrap_or(false) {
                // A piece is credited in full to every file it touches, so the
                // held total can exceed the file's own length across a
                // boundary. That is clamped per file rather than globally.
                held += u64::from(piece_length);
            }
            piece += 1;
        }
        out.push(FileProgress {
            index: index as u32,
            held_bytes: held.min(*length),
            total_bytes: *length,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piece_scores_the_smallest_file_it_touches() {
        // Two 100-byte pieces; file A is 150 bytes so it spans both, file B is
        // 50 bytes and lives entirely in the second. The piece holding both
        // scores B, because B is what finishes soonest.
        let layout = FileLayout::new(vec![(0, 150), (150, 50)]);
        let scores = layout.score_by_smallest_file(100, 2);
        assert_eq!(scores[0], 150, "piece 0 only touches file A");
        assert_eq!(scores[1], 50, "piece 1 holds all of file B");
    }

    #[test]
    fn a_piece_with_no_file_scores_last() {
        // A torrent with a gap in its layout must not have that piece jump to
        // the front of the queue.
        let layout = FileLayout::new(vec![(0, 50)]);
        let scores = layout.score_by_smallest_file(50, 3);
        assert_eq!(scores[0], 50);
        assert_eq!(scores[1], u64::MAX, "an empty piece sorts last");
        assert_eq!(scores[2], u64::MAX);
    }

    #[test]
    fn a_file_ending_exactly_at_a_piece_boundary_is_not_touched() {
        // Half-open ranges: file A ends at 100, piece 1 starts at 100. They do
        // not overlap, so piece 1 must not inherit A's length.
        let layout = FileLayout::new(vec![(0, 100)]);
        let scores = layout.score_by_smallest_file(100, 2);
        assert_eq!(scores[0], 100);
        assert_eq!(scores[1], u64::MAX, "no overlap, so no score");
    }

    #[test]
    fn the_largest_file_rule_uses_the_same_geometry() {
        let layout = FileLayout::new(vec![(0, 150), (150, 50)]);
        let scores = layout.score_by_largest_file(100, 2);
        assert_eq!(scores[0], 150);
        assert_eq!(scores[1], 150, "piece 1 holds all of B and part of A");
    }

    #[test]
    fn scores_drive_a_rule_that_reverses_the_order() {
        // The two rules are inverses, which is the point: the same layout yields
        // either order once the scores are ranked.
        let layout = FileLayout::new(vec![(0, 150), (150, 50)]);
        let smallest = Precomputed::from_scores(&layout.score_by_smallest_file(100, 2));
        let largest = Precomputed::from_scores(&layout.score_by_largest_file(100, 2));
        assert_eq!(smallest.priority(1), 0, "smallest file first");
        assert_eq!(largest.priority(1), 1, "and the other way round");
        assert_eq!(largest.priority(0), 0, "largest file first");
    }

    #[test]
    fn an_empty_layout_scores_every_piece_last() {
        let layout = FileLayout::default();
        assert!(layout.is_empty());
        let scores = layout.score_by_smallest_file(100, 2);
        assert_eq!(scores, vec![u64::MAX, u64::MAX]);
    }

    #[test]
    fn layout_is_ordered_regardless_of_input_order() {
        // Torrent files arrive in torrent order, which is not always offset
        // order, and the scoring must not depend on it.
        let shuffled = FileLayout::from_torrent(100, &[(150, 50), (0, 150)]);
        let ordered = FileLayout::new(vec![(0, 150), (150, 50)]);
        assert_eq!(
            shuffled.score_by_smallest_file(100, 2),
            ordered.score_by_smallest_file(100, 2),
            "the same answer either way"
        );
    }

    #[test]
    fn a_file_entirely_within_one_piece_takes_that_pieces_state() {
        // Four 100-byte pieces; file A fills piece 0, file B fills piece 1.
        let files = vec![(0u64, 100u64), (100, 100)];
        let mut have = vec![false; 4];
        have[0] = true;
        let progress = file_progress(&files, 100, &have);
        assert_eq!(progress[0].held_bytes, 100, "A is whole");
        assert!(progress[0].is_complete());
        assert_eq!(progress[1].held_bytes, 0, "B is untouched");
        assert_eq!(progress[1].percent(), 0);
    }

    #[test]
    fn a_file_spanning_two_pieces_needs_both() {
        // File A is 250 bytes across pieces 0, 1 and 2. Holding only the first
        // two must not report it complete, which is the case a naive
        // "any piece touched" check would get wrong.
        let files = vec![(0u64, 250u64)];
        let mut have = vec![false; 4];
        have[0] = true;
        have[1] = true;
        let progress = file_progress(&files, 100, &have);
        assert_eq!(progress[0].held_bytes, 200, "two pieces held");
        assert!(!progress[0].is_complete(), "the third piece is missing");
        have[2] = true;
        assert!(file_progress(&files, 100, &have)[0].is_complete());
    }

    #[test]
    fn a_straddling_piece_is_credited_to_both_files() {
        // Pieces 100 bytes, file A ends at 150 and file B starts there, so both
        // touch piece 1. Crediting the piece in full to each is the deliberate
        // over-count documented on the type.
        let files = vec![(0u64, 150u64), (150, 50u64)];
        let mut have = vec![false; 2];
        have[0] = true;
        have[1] = true;
        let progress = file_progress(&files, 100, &have);
        assert!(progress[0].is_complete());
        assert!(progress[1].is_complete(), "B lives in the second piece");
        // Each is clamped to its own length, so neither reports over 100%.
        assert_eq!(progress[0].percent(), 100);
        assert_eq!(progress[1].percent(), 100);
        assert!(progress[0].held_bytes <= 150);
        assert!(progress[1].held_bytes <= 50);
    }

    #[test]
    fn a_piece_beyond_the_file_count_does_not_divide_by_zero() {
        // A torrent whose last piece is short, and an empty file, both occur.
        let files = vec![(0u64, 0u64)];
        let progress = file_progress(&files, 100, &[false, false]);
        assert_eq!(progress[0].total_bytes, 0);
        assert_eq!(progress[0].percent(), 100, "an empty file counts as done");
    }

    #[test]
    fn a_torrent_with_no_files_yields_no_rows() {
        // A magnet whose metadata has not arrived.
        assert!(file_progress(&[], 100, &[true, true]).is_empty());
    }

    #[test]
    fn a_file_is_only_complete_when_its_pieces_are_all_held() {
        let files = vec![(0u64, 400u64)];
        let mut have = vec![false; 4];
        for held in 1..=4usize {
            have[held - 1] = true;
            let done = file_progress(&files, 100, &have)[0].is_complete();
            assert_eq!(done, held == 4, "complete only at four of four");
        }
    }

    #[test]
    fn percent_saturates_rather_than_exceeding_a_hundred() {
        // Crediting a straddling piece in full could otherwise push a file past
        // 100%, which would look like a bug in a progress column.
        let p = FileProgress {
            index: 0,
            held_bytes: 100,
            total_bytes: 50,
        };
        assert_eq!(p.percent(), 100, "clamped");
    }

    #[test]
    fn no_preference_ranks_every_piece_equally() {
        // The shipped default must not perturb selection at all, or enabling
        // the architecture would change behaviour.
        let rule = NoPreference;
        for piece in [0u32, 1, 7, 999] {
            assert_eq!(rule.priority(piece), 0);
        }
    }

    #[test]
    fn the_default_is_the_no_preference_rule() {
        // `Default` is what an engine constructs when no rule is configured, so
        // this is the path that has to be inert.
        let rule = <NoPreference as Default>::default();
        assert_eq!(rule.priority(0), NoPreference.priority(0));
    }

    #[test]
    fn precomputed_orders_ascending_by_score() {
        // Smallest first: the piece with the lowest score gets priority 0.
        let rule = Precomputed::from_scores(&[500, 10, 300]);
        assert_eq!(rule.priority(1), 0, "the smallest is wanted first");
        assert_eq!(rule.priority(2), 1);
        assert_eq!(rule.priority(0), 2, "the largest is wanted last");
    }

    #[test]
    fn equal_scores_keep_a_stable_order() {
        // Determinism matters: an unstable sort would reorder pieces between
        // runs and make a stalled download hard to reason about.
        let rule = Precomputed::from_scores(&[7, 7, 7]);
        let ranks: Vec<Priority> = (0..3).map(|p| rule.priority(p)).collect();
        assert_eq!(ranks, vec![0, 1, 2]);
    }

    #[test]
    fn a_piece_past_the_end_of_the_table_ranks_last() {
        // A rule built from a stale torrent must not be able to stall the
        // download, so an unknown piece ranks worst rather than panicking.
        let rule = Precomputed::from_scores(&[1, 2]);
        assert_eq!(rule.priority(50), i64::MAX);
    }

    #[test]
    fn an_empty_rule_ranks_everything_last_but_does_not_panic() {
        let rule = Precomputed::default();
        assert!(rule.is_empty());
        assert_eq!(rule.priority(0), i64::MAX);
    }

    #[test]
    fn by_file_length_ranks_by_the_supplied_score() {
        // This is the smallest-file-first shape, unused by default.
        let rule = ByFileLength::new(vec![900, 20, 400]);
        assert_eq!(rule.priority(1), 20);
        assert_eq!(rule.priority(2), 400);
        assert_eq!(rule.priority(0), 900);
    }

    #[test]
    fn a_closure_is_itself_a_rule() {
        // Rules should not need a struct each; the blanket impl covers both
        // plain functions and lambdas.
        let rule = |piece: u32| if piece == 3 { -1 } else { 0 };
        assert_eq!(rule.priority(3), -1);
        assert_eq!(rule.priority(4), 0);

        fn only_zero(piece: u32) -> Priority {
            if piece == 0 { -1 } else { 0 }
        }
        assert_eq!(only_zero.priority(0), -1);
    }

    #[test]
    fn a_rule_may_return_negative_priorities() {
        // Booleans and "wanted/not" rules need a value below the default zero.
        let custom = Precomputed::new(vec![-5, 0, 0]);
        assert_eq!(custom.priority(0), -5);
        assert!(custom.priority(0) < NoPreference.priority(0));
    }

    #[test]
    fn a_constant_rule_cannot_reorder_anything() {
        // The property the selector relies on for tie-breaking: a rule that
        // ranks every piece the same cannot change which piece wins.
        let constant = |_: u32| 0i64;
        assert_eq!(constant.priority(0), constant.priority(999));
        // A rule built from equal scores still assigns distinct positions, which
        // is why the selector has to treat equal *priorities* as a tie and fall
        // back to rarity rather than trusting the ranking outright.
        let rule = Precomputed::from_scores(&[5, 5, 5, 5]);
        let distinct: std::collections::HashSet<Priority> =
            (0..4).map(|p| rule.priority(p)).collect();
        assert_eq!(distinct.len(), 4, "positions are distinct even for equal scores");
    }
}
