//! The piece map: a grid of cells for the selected torrent, drawn below the
//! list.
//!
//! The grid fits in four rows. Each cell represents one piece when space
//! allows, or a range of consecutive pieces for larger torrents. The detail
//! row shows block progress for the first active piece (FR-37).
//!
//! The layout maths lives here, away from GDI, so it can be tested without a
//! window. `underpass-ui` has no integration tests today, and this is the part that
//! would silently go wrong at a different window width (FR-46).

use crate::model::TorrentRow;

/// The height of the map panel, in logical pixels, excluding the detail section.
///
/// Sized so a common torrent's pieces fit in a few rows without the panel
/// dominating the window.
pub const MAP_HEIGHT: i32 = 96;
/// The height of one line of block detail.
pub const DETAIL_HEIGHT: i32 = 22;
pub(crate) const DETAIL_GAP: i32 = 4;
pub(crate) const ACTIVE_COUNT_HEIGHT: i32 = 16;
/// A cell is at most this many logical pixels on a side; smaller torrents get
/// smaller cells rather than a sparse grid with huge gaps.
pub const MAX_CELL: i32 = 8;
/// The gap between cells, so adjacent pieces stay distinguishable.
pub const CELL_GAP: i32 = 1;
const MAX_GRID_ROWS: usize = 4;
/// The height of the label above the grid.
pub const MAP_LABEL_HEIGHT: i32 = 16;

/// How a single piece is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellState {
    /// Held and verified.
    Have,
    /// Being assembled right now.
    Active,
    /// Not held.
    Missing,
}

/// The state of one piece, given the row's map data.
pub fn cell_state(row: &TorrentRow, piece: u32) -> CellState {
    if row.active_pieces.binary_search(&piece).is_ok() {
        return CellState::Active;
    }
    match row.piece_states.get(piece as usize) {
        Some(true) => CellState::Have,
        // A piece beyond the end of the map is missing rather than unknown:
        // it is a piece the torrent does not have, so there is nothing to draw.
        _ => CellState::Missing,
    }
}

/// The cell grid for a piece map of `piece_count` pieces in `width` pixels.
///
/// Returns `(cell, per_row)` where `cell` is the cell side in pixels and
/// `per_row` is how many cells fit across. `cell` is at least 1, so a torrent
/// with more pieces than the window can show still draws something rather than
/// dividing to zero.
pub fn grid_layout(piece_count: usize, width: i32) -> (i32, usize) {
    if piece_count == 0 || width <= 0 {
        return (0, 0);
    }
    // The cell pitch is the cell plus its gap; the grid must fit in `width`.
    let pitch = (MAX_CELL + CELL_GAP).max(1);
    // As many cells per row as fit, so a wide window uses its space and a
    // narrow one wraps rather than clipping.
    let per_row = ((width / pitch).max(1) as usize).min(piece_count);
    // If the cells are capped at `MAX_CELL`, the row is under-filled on a wide
    // window, which looks deliberate rather than broken: the alternative is
    // huge cells for a small torrent.
    let cell = ((width / per_row.max(1) as i32) - CELL_GAP).clamp(1, MAX_CELL);
    (cell, per_row)
}

/// Where one cell is drawn, in window coordinates.
///
/// `origin_x` and `origin_y` are the grid's top-left, `cell` the cell side from
/// [`grid_layout`], and `per_row` the row width. Returns `None` for an empty grid.
pub fn cell_rect(
    piece: u32,
    cell: i32,
    per_row: usize,
    origin_x: i32,
    origin_y: i32,
) -> Option<(i32, i32)> {
    if per_row == 0 {
        return None;
    }
    let index = piece as usize;
    let row = index / per_row;
    let col = index % per_row;
    let pitch = cell + CELL_GAP;
    Some((origin_x + col as i32 * pitch, origin_y + row as i32 * pitch))
}

/// How many rows of cells `piece_count` pieces occupy, up to four.
pub fn grid_rows(piece_count: usize, per_row: usize) -> usize {
    if per_row == 0 {
        return 0;
    }
    grid_cell_count(piece_count, per_row).div_ceil(per_row)
}

pub(crate) fn grid_height(piece_count: usize, cell: i32, per_row: usize) -> i32 {
    grid_rows(piece_count, per_row) as i32 * (cell + CELL_GAP)
}

/// The number of visible cells, including groups of pieces for large torrents.
pub(crate) fn grid_cell_count(piece_count: usize, per_row: usize) -> usize {
    piece_count.min(per_row * MAX_GRID_ROWS)
}

/// The completed and total pieces in a cell, and whether any is active.
pub(crate) fn cell_progress(row: &TorrentRow, index: usize, cells: usize) -> (usize, usize, bool) {
    if cells == row.piece_count as usize {
        let state = cell_state(row, index as u32);
        return (
            usize::from(state == CellState::Have),
            1,
            state == CellState::Active,
        );
    }

    let boundary = |index: usize| {
        (index as u64 * u64::from(row.piece_count) / cells as u64) as usize
    };
    let start = boundary(index);
    let end = boundary(index + 1);
    let completed = row
        .piece_states
        .get(start..end.min(row.piece_states.len()))
        .unwrap_or_default()
        .iter()
        .filter(|&&have| have)
        .count();
    let next_active = row.active_pieces.partition_point(|&piece| (piece as usize) < start);
    let active = row
        .active_pieces
        .get(next_active)
        .is_some_and(|&piece| (piece as usize) < end);
    (completed, end - start, active)
}

/// The height the panel needs for a piece map at a given width.
///
/// This mirrors what the window reserves, so the two cannot drift: the grid
/// wraps as the window narrows, and reserving against a fixed width would let
/// the map run over the buttons at the minimum size (FR-46).
pub fn panel_height_at(piece_count: usize, width: i32, show_detail: bool) -> i32 {
    if piece_count == 0 {
        return 0;
    }
    let (cell, per_row) = grid_layout(piece_count, width);
    if cell == 0 {
        return 0;
    }
    MAP_LABEL_HEIGHT
        + grid_height(piece_count, cell, per_row)
        + if show_detail {
            DETAIL_GAP + DETAIL_HEIGHT + ACTIVE_COUNT_HEIGHT
        } else {
            0
        }
}

/// The height the map panel needs for a piece count, in logical pixels.
///
/// Includes the caption and the detail section, so the caller can reserve the space
/// before painting rather than discovering it is too late.
pub fn panel_height(piece_count: usize, show_detail: bool) -> i32 {
    panel_height_at(piece_count, DEFAULT_MAP_WIDTH, show_detail)
}

/// The width used to size the panel before the real client width is known.
///
/// The window is created at a known width, so the panel reserves against that
/// and the grid is laid out again at paint time against the real one.
pub const DEFAULT_MAP_WIDTH: i32 = 900;

/// The selected fraction and the whole torrent use different denominators.
pub fn caption(row: &TorrentRow) -> String {
    let grouped = |value: u32| {
        let digits = value.to_string();
        let mut out = String::new();
        for (i, digit) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(digit);
        }
        out
    };
    format!("Selected pieces {}    All pieces {} / {}    ·    {}",
        row.percent(), grouped(row.completed_pieces), grouped(row.piece_count), row.name)
}

/// The block detail line for the first piece still arriving.
///
/// Returns `None` when nothing is in progress, which is the common case for a
/// seeded or paused torrent, so the row is not drawn at all.
pub fn detail_line(row: &TorrentRow) -> Option<String> {
    let piece = *row.active_pieces.first()?;
    let (held, total) = *row.active_progress.first().unwrap_or(&(0, 0));
    if total == 0 {
        return None;
    }
    Some(format!(
        "piece {}: {} of {} blocks",
        piece + 1,
        held,
        total
    ))
}

/// The block cells for the detail row, as `(held, total)` fractions.
///
/// The painter needs the same counts the caption shows, so they are returned
/// together rather than re-derived at paint time.
pub fn detail_blocks(row: &TorrentRow) -> Option<(u32, u32)> {
    row.active_pieces.first()?;
    let (held, total) = *row.active_progress.first()?;
    (total > 0).then_some((held, total))
}

pub(crate) fn active_count_label(row: &TorrentRow) -> String {
    let count = row.active_pieces.len();
    if count == 1 {
        "1 piece is active, one is shown".into()
    } else {
        format!("{count} pieces are active, one is shown")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::UiState;
    use std::sync::Arc;

    fn row_with(pieces: usize, have: usize, active: &[u32]) -> TorrentRow {
        let mut states = vec![false; pieces];
        for h in states.iter_mut().take(have) {
            *h = true;
        }
        TorrentRow {
            priority: Default::default(),
            id: 1,
            name: "example".into(),
            state: UiState::Downloading,
            fraction: 0.0,
            downloaded: 0,
            uploaded: 0,
            download_rate: 0,
            upload_rate: 0,
            connected_peers: 0,
            known_peers: 0,
            banned_peers: 0,
            peers: std::sync::Arc::from([]),
            trackers: std::sync::Arc::from([]),
            reason: None,
            total_length: 0,
            piece_count: pieces as u32,
            completed_pieces: have as u32,
            download_dir: String::new(),
            files: Arc::from(Vec::<String>::new()),
            file_sizes: Arc::from(Vec::<u64>::new()),
            file_progress: Arc::from(Vec::<u32>::new()),
            file_priorities: Arc::from([]),
            seeding: Default::default(),
            download_limit: None,
            upload_limit: None,
            unreconcilable: false,
            piece_states: Arc::from(states),
            active_pieces: Arc::from(active.to_vec()),
            active_progress: Arc::from(active.iter().map(|_| (1u32, 4u32)).collect::<Vec<_>>()),
        }
    }

    #[test]
    fn a_held_piece_reads_as_have() {
        let row = row_with(10, 3, &[]);
        assert_eq!(cell_state(&row, 0), CellState::Have);
        assert_eq!(cell_state(&row, 4), CellState::Missing);
    }

    #[test]
    fn a_piece_being_assembled_reads_as_active() {
        // The active state wins over the map, because a piece arriving has not
        // been verified yet even if its flag was somehow set.
        let row = row_with(10, 0, &[2, 5]);
        assert_eq!(cell_state(&row, 2), CellState::Active);
        assert_eq!(cell_state(&row, 5), CellState::Active);
        assert_eq!(cell_state(&row, 3), CellState::Missing);
    }

    #[test]
    fn a_piece_past_the_end_of_the_map_reads_as_missing() {
        // A torrent's last piece is short, and the map may name fewer entries
        // than the piece count implies; asking beyond it must not panic.
        let row = row_with(4, 4, &[]);
        assert_eq!(cell_state(&row, 99), CellState::Missing);
    }

    #[test]
    fn the_grid_fits_the_width_it_is_given() {
        // FR-46: the grid has to stay inside the window at every DPI, so the
        // cells shrink rather than running past the right edge.
        for width in [200, 400, 900, 1800] {
            let (cell, per_row) = grid_layout(1000, width);
            assert!(cell >= 1, "a cell is always drawable at width {width}");
            let used = per_row as i32 * (cell + CELL_GAP) - CELL_GAP;
            assert!(
                used <= width.max(1),
                "grid {used} overflows width {width}"
            );
        }
    }

    #[test]
    fn a_small_torrent_does_not_get_enormous_cells() {
        // Four pieces in a wide window should be four small cells, not four
        // huge ones: a sparse grid of 200-pixel cells reads as a bug.
        let (cell, per_row) = grid_layout(4, 900);
        assert!(cell <= MAX_CELL, "the cell is capped");
        assert_eq!(per_row, 4, "all four fit on one row");
    }

    #[test]
    fn a_large_torrent_wraps_onto_exactly_four_rows() {
        for width in [1, 300, 900, 1800] {
            let (_, per_row) = grid_layout(5000, width);
            assert_eq!(grid_rows(5000, per_row), 4);
            assert_eq!(grid_cell_count(5000, per_row), per_row * 4);
        }
    }

    #[test]
    fn grouped_cells_cover_every_piece_in_order() {
        let row = row_with(11, 4, &[10]);
        let cells = grid_cell_count(11, 1);
        assert_eq!(cell_progress(&row, 0, cells), (2, 2, false));
        assert_eq!(cell_progress(&row, 1, cells), (2, 3, false));
        assert_eq!(cell_progress(&row, 2, cells), (0, 3, false));
        assert_eq!(cell_progress(&row, 3, cells), (0, 3, true));
    }

    #[test]
    fn an_empty_torrent_lays_out_as_nothing() {
        // A placeholder row has no pieces; the panel must not divide by zero.
        assert_eq!(grid_layout(0, 900), (0, 0));
        assert_eq!(grid_rows(0, 900), 0);
        assert_eq!(panel_height(0, true), 0, "no panel is reserved");
    }

    #[test]
    fn a_narrow_width_still_yields_a_drawable_cell() {
        // A window narrower than one cell pitch must still divide safely.
        let (cell, per_row) = grid_layout(100, 1);
        assert_eq!(cell, 1);
        assert!(per_row >= 1);
    }

    #[test]
    fn cells_lay_out_left_to_right_and_top_to_bottom() {
        let (cell, per_row) = grid_layout(100, 900);
        let first = cell_rect(0, cell, per_row, 10, 20).unwrap();
        let second = cell_rect(1, cell, per_row, 10, 20).unwrap();
        let wrapped = cell_rect(per_row as u32, cell, per_row, 10, 20).unwrap();
        assert!(second.0 > first.0, "the next cell is to the right");
        assert_eq!(first.1, second.1, "and on the same row");
        assert!(wrapped.1 > first.1, "a wrapped cell is lower");
        assert_eq!(wrapped.0, first.0, "and back at the left edge");
    }

    #[test]
    fn no_cells_are_placed_without_a_row_width() {
        assert_eq!(cell_rect(0, 4, 0, 0, 0), None);
    }

    #[test]
    fn the_detail_row_reports_the_first_active_piece() {
        let row = row_with(10, 0, &[3, 6, 8]);
        assert_eq!(detail_line(&row).as_deref(), Some("piece 4: 1 of 4 blocks"));
        assert_eq!(detail_blocks(&row), Some((1, 4)));
        assert_eq!(active_count_label(&row), "3 pieces are active, one is shown");
        let single = row_with(10, 0, &[3]);
        assert_eq!(active_count_label(&single), "1 piece is active, one is shown");
    }

    #[test]
    fn a_torrent_with_nothing_in_progress_has_no_detail_row() {
        // The common case for a seed: nothing is being assembled, so the row is
        // not drawn and the panel is shorter.
        let row = row_with(10, 10, &[]);
        assert_eq!(detail_line(&row), None);
        assert_eq!(detail_blocks(&row), None);
    }

    #[test]
    fn a_piece_with_no_blocks_drawn_has_no_detail_row() {
        // A zero block count would divide by zero in the painter.
        let mut row = row_with(10, 0, &[1]);
        row.active_progress = Arc::from(vec![(0u32, 0u32)]);
        assert_eq!(detail_line(&row), None);
        assert_eq!(detail_blocks(&row), None);
    }

    #[test]
    fn the_panel_is_taller_with_a_detail_row() {
        let with = panel_height(500, true);
        let without = panel_height(500, false);
        assert_eq!(with - without, DETAIL_GAP + DETAIL_HEIGHT + ACTIVE_COUNT_HEIGHT);
    }

    #[test]
    fn the_panel_grows_with_the_piece_count() {
        // More pieces means more rows, so the reserved space has to grow or the
        // grid is drawn over the buttons.
        let few = panel_height(100, true);
        let many = panel_height(20_000, true);
        assert!(many > few, "many {many} > few {few}");
    }

    #[test]
    fn a_narrower_window_reserves_more_height() {
        // FR-46 regression: reserving against a fixed width under-reserves as
        // the window narrows, because the grid wraps onto more rows, and the map
        // then runs over the buttons.
        let wide = panel_height_at(290, 900, false);
        let narrow = panel_height_at(290, 700, false);
        assert!(
            narrow > wide,
            "narrow {narrow} reserves more than wide {wide}"
        );
    }

    #[test]
    fn the_reserved_height_covers_the_drawn_grid() {
        // The reserved height and the drawn grid are computed from the same
        // layout, so the panel can never be shorter than what it paints.
        for width in [300, 500, 700, 900, 1400] {
            let height = panel_height_at(1055, width, true);
            let (cell, per_row) = grid_layout(1055, width);
            let rows = grid_rows(1055, per_row) as i32;
            let drawn_height = MAP_LABEL_HEIGHT
                + rows * (cell + CELL_GAP)
                + DETAIL_GAP
                + DETAIL_HEIGHT
                + ACTIVE_COUNT_HEIGHT;
            assert!(
                height >= drawn_height,
                "width {width}: reserved {height} < drawn {drawn_height}"
            );
        }
    }

    #[test]
    fn a_zero_width_reserves_nothing() {
        assert_eq!(panel_height_at(1055, 0, true), 0);
    }

    #[test]
    fn the_caption_names_the_torrent_and_its_progress() {
        let mut row = row_with(1429, 892, &[]);
        row.fraction = 0.752;
        let text = caption(&row);
        assert!(text.contains("example"), "{text}");
        assert!(text.contains("All pieces 892 / 1,429") && text.contains("Selected pieces 75.2%"), "{text}");
    }


}
