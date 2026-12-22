//! Painting: the torrent list, the details pane and the toolbar buttons (FR-43).

use crate::file_tree::{FileTree, ROW_HEIGHT as FILE_ROW_HEIGHT};
use crate::icons::{self};
use crate::theme::{dark_theme, theme_brush, win_color};
use crate::details_list::{self, List};
use crate::model::{TorrentRow, UiState};
use crate::speed_graph::{peaks, SpeedHistory, HISTORY_WINDOW};
use underpass_core::FilePriority;
use std::time::Instant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BACKGROUND_MODE, BeginPaint, BitBlt, COLOR_BTNFACE, COLOR_BTNSHADOW, COLOR_GRAYTEXT,
    COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateCompatibleBitmap,
    CreateCompatibleDC, CreatePen, CreateSolidBrush, DeleteDC, DRAW_TEXT_FORMAT,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    DrawTextW, EndPaint, FillRect, FrameRect, HBITMAP, HDC,
    InvalidateRect, PAINTSTRUCT, Polyline, PS_DASH, PS_SOLID, SelectObject, SetBkMode, SetTextColor,
    SRCCOPY,
};
use windows::Win32::Graphics::Gdi::GetTextExtentPoint32W;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
    TCM_GETCURSEL, TCM_GETITEMRECT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, IsWindowEnabled,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{AppState, St, BTN_PAUSE, BTN_REMOVE, BTN_START, BTN_VERIFY, DETAILS_TABS, DETAILS_TAB_HEIGHT, DETAILS_TAB_WIDTH, DetailsTab, EDGE_PAD, ID_STATUS, ID_STATUS_SUPPORT, ID_STATUS_VPN, MIN_SPEED_GRAPH_HEIGHT, STATUS_HEIGHT, TOOLBAR_BUTTONS, TOOLBAR_HEIGHT, dpi_of, rgb, scale, to_wide};
use super::layout::{layout, HEADER_H, ROW_H, DETAIL_BAR_H, Column, col, flex_col, COLUMNS, COMPACT_COLUMNS, column_widths, rows_that_fit, clamp_scroll};
use super::format::{row_cells, format_status, format_vpn, format_threads};

pub(super) fn paint_details_tabs(tabs: HWND, parent: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: BeginPaint and EndPaint bracket this paint of the tab control,
    // and `ps` lives across both. `client`, `rect` and `extent` are live
    // locals the calls write into; TCM_GETITEMRECT's LPARAM points at `rect`,
    // the RECT that message fills. Each `text` buffer is a non-empty label
    // whose length DrawTextW is given. The control's font is selected into
    // the DC only for the loop and the previous one is put back before
    // EndPaint releases the DC.
    unsafe {
        let dc = BeginPaint(tabs, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(tabs, &mut client);
        FillRect(dc, &client, theme_brush(dc, COLOR_BTNFACE));
        let divider = RECT { top: client.bottom - 1, ..client };
        FillRect(dc, &divider, theme_brush(dc, COLOR_BTNSHADOW));
        let font = SendMessageW(tabs, WM_GETFONT, WPARAM(0), LPARAM(0));
        let previous = (font.0 != 0).then(|| SelectObject(dc, HGDIOBJ(font.0 as *mut _)));
        let selected = SendMessageW(tabs, TCM_GETCURSEL, WPARAM(0), LPARAM(0)).0 as usize;
        let dpi = dpi_of(parent);
        SetBkMode(dc, BACKGROUND_MODE(1));
        let color = win_color(COLOR_WINDOWTEXT);
        SetTextColor(dc, color);
        let icon_size = scale(16, dpi);
        let gap = scale(5, dpi);
        let inset = scale(4, dpi);
        for (index, &(_, label, icon)) in DETAILS_TABS.iter().enumerate() {
            let mut rect = RECT::default();
            if SendMessageW(tabs, TCM_GETITEMRECT, WPARAM(index), LPARAM(&mut rect as *mut _ as isize)).0 == 0 {
                continue;
            }
            rect.bottom = client.bottom;
            if index == selected {
                FillRect(dc, &rect, theme_brush(dc, COLOR_WINDOW));
                FrameRect(dc, &rect, theme_brush(dc, COLOR_BTNSHADOW));
                let underline = RECT { top: rect.bottom - scale(4, dpi), ..rect };
                FillRect(dc, &underline, theme_brush(dc, COLOR_HIGHLIGHT));
            }
            let mut text: Vec<_> = label.encode_utf16().collect();
            let mut extent = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &text, &mut extent);
            let left = rect.left + inset.max((rect.right - rect.left - icon_size - gap - extent.cx) / 2);
            let top = rect.top + (rect.bottom - rect.top - icon_size) / 2;
            icons::draw(dc, icon, left, top, icon_size, color);
            let mut label_rect = RECT { left: left + icon_size + gap, right: rect.right - inset, ..rect };
            DrawTextW(dc, &mut text, &mut label_rect, DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
            if index == selected && windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() == tabs {
                let inset = scale(3, dpi);
                let focus = RECT {
                    left: rect.left + inset,
                    top: rect.top + inset,
                    right: rect.right - inset,
                    bottom: rect.bottom - inset,
                };
                let _ = windows::Win32::Graphics::Gdi::DrawFocusRect(dc, &focus);
            }
        }
        if let Some(font) = previous {
            SelectObject(dc, font);
        }
        let _ = EndPaint(tabs, &ps);
    }
}

/// Compare rows by stable position only while membership and order match.
/// Structural changes also affect the scroll marker and the detail layout.
pub(super) fn update_snapshot(hwnd: HWND, st: St, model: super::ViewModel) {
    let mut client = RECT::default();
    let dpi = dpi_of(hwnd);
    // SAFETY: GetClientRect writes a local. InvalidateRect schedules painting
    // without dispatching messages while we hold the mutable state borrow.
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
        let s = &mut *st.0;
        let had_samples = s.selected.first().is_some_and(|id| s.speed_history.has_samples(*id));
        s.speed_history.record(&model);
        let old = std::mem::replace(&mut s.model, model);
        let structural = !s.view.loaded || old.plugins.column != s.model.plugins.column
            || old.torrents.len() != s.model.torrents.len()
            || old.torrents.iter().zip(&s.model.torrents).any(|(a,b)|
                a.id != b.id || a.name != b.name || a.state != b.state);
        s.view.loaded = true;
        if structural {
            s.refilter();
            let _ = InvalidateRect(hwnd, None, false);
        } else {
            let pane = s.pane(client, dpi);
            let top = s.top(dpi);
            let height = scale(ROW_H, dpi);
            let visible = rows_that_fit(pane.top, top, height);
            for (line, &index) in s.view.indices.iter().skip(s.scroll).take(visible).enumerate() {
                let a = &old.torrents[index];
                let b = &s.model.torrents[index];
                if a.fraction != b.fraction || a.reason != b.reason || a.total_length != b.total_length
                    || a.download_rate != b.download_rate || a.upload_rate != b.upload_rate
                    || a.connected_peers != b.connected_peers || a.known_peers != b.known_peers
                    || a.banned_peers != b.banned_peers || a.priority != b.priority || old.plugins.cells.get(&a.id) != s.model.plugins.cells.get(&b.id)
                {
                    let y = top + line as i32 * height;
                    let band = RECT { top: y, bottom: y + height, ..client };
                    let _ = InvalidateRect(hwnd, Some(&band), false);
                }
            }
            if let Some(&id) = s.selected.first() {
                if had_samples != s.speed_history.has_samples(id) || old.row(id) != s.model.row(id) {
                    let _ = InvalidateRect(hwnd, Some(&pane), false);
                }
            }
        }
    }
    sync_status(hwnd, st);
}

fn sync_status(hwnd: HWND, st: St) {
    // Status bar text (FR-41, NFR-13). A static control repaints itself on
    // every SetWindowText, so each is only told when its text changed.
    // SAFETY: `st` came from state_of (St's invariant). The state is reached
    // only through place expressions on `st.0` whose borrows end with their
    // statement, so none is alive when SetWindowTextW or `layout` send
    // messages that can re-enter the window procedure. Each text buffer is
    // NUL-terminated by to_wide and outlives its SetWindowTextW call; the
    // controls are the window's own children, and a stale handle makes the
    // calls fail.
    unsafe {
        let status = format_status(&(*st.0).model.status);
        if status != (*st.0).status_text {
            if let Ok(control) = GetDlgItem(hwnd, ID_STATUS) {
                let wide_buf = to_wide(&status);
                let _ = SetWindowTextW(control, PCWSTR(wide_buf.as_ptr()));
            }
            (*st.0).status_text = status;
        }
        let support = format_threads(&(*st.0).model.status);
        if support != (*st.0).support_text {
            if let Ok(control) = GetDlgItem(hwnd, ID_STATUS_SUPPORT) {
                let wide_buf = to_wide(&support);
                let _ = SetWindowTextW(control, PCWSTR(wide_buf.as_ptr()));
            }
            (*st.0).support_text = support;
        }
        let vpn = format_vpn(&(*st.0).model.status);
        if vpn != (*st.0).vpn_text {
            let shown: &String = &(*st.0).vpn_text;
            let resize = vpn.is_empty() != shown.is_empty();
            if let Ok(control) = GetDlgItem(hwnd, ID_STATUS_VPN) {
                let wide_buf = to_wide(&vpn);
                let _ = SetWindowTextW(control, PCWSTR(wide_buf.as_ptr()));
                // The colour follows the state, so repaint even if only it changed.
                let _ = InvalidateRect(control, None, true);
            }
            (*st.0).vpn_text = vpn;
            if resize {
                layout(hwnd);
            }
        }
    }
}

/// Paint the column header, one row per torrent, and the status strip.
///
/// Everything is drawn into an off-screen bitmap and copied to the window in
/// one step, so the 4 Hz refresh does not flicker.
pub(super) fn paint(hwnd: HWND, st: St) {
    super::find::sync(hwnd, st);
    sync_details_lists(hwnd, st);
    // The buttons' wanted states are worked out first, so no reference into
    // the state is alive while EnableWindow messages the buttons.
    // SAFETY: `st` came from state_of (St's invariant), and this block only
    // reads the state; the reference ends with it.
    let wanted = unsafe {
        let state = &*st.0;
        let rows = || state.selected.iter().filter_map(|id| state.model.row(*id));
        let any = rows().next().is_some();
        [
            (BTN_START, rows().any(|r| r.state.is_idle() || r.state.is_problem())),
            (BTN_PAUSE, rows().any(|r| !r.state.is_idle())),
            (BTN_VERIFY, any),
            (BTN_REMOVE, any),
        ]
    };
    for (id, enabled) in wanted {
        // SAFETY: calls on the main window's own buttons, by handle; a stale
        // handle makes them fail, not misbehave.
        unsafe {
            if let Ok(button) = GetDlgItem(hwnd, id) {
                if IsWindowEnabled(button).as_bool() != enabled {
                    let _ = EnableWindow(button, enabled);
                }
            }
        }
    }

    let mut ps = PAINTSTRUCT::default();
    let mut rc = RECT::default();
    // SAFETY: BeginPaint fills `ps`, which lives until the EndPaint at the
    // end of this function (or the one just below); GetClientRect fills `rc`,
    // a live local.
    let screen = unsafe {
        let screen = BeginPaint(hwnd, &mut ps);
        let _ = GetClientRect(hwnd, &mut rc);
        screen
    };
    let width = rc.right - rc.left;
    let height = rc.bottom - rc.top;
    if width <= 0 || height <= 0 {
        // SAFETY: ends the paint begun above with the same PAINTSTRUCT.
        let _ = unsafe { EndPaint(hwnd, &ps) };
        return;
    }

    // The off-screen surface. If either allocation fails, paint straight to
    // the window instead: a flicker is better than a blank window.
    // SAFETY: `mem` and `bitmap` are created here from the paint DC; the
    // bitmap is selected into `mem` only when both exist, and the block after
    // paint_list selects it back out before deleting either.
    let (mem, bitmap, buffered, previous_bitmap) = unsafe {
        let mem = CreateCompatibleDC(screen);
        let bitmap = if mem.is_invalid() {
            HBITMAP::default()
        } else {
            CreateCompatibleBitmap(screen, width, height)
        };
        let buffered = !mem.is_invalid() && !bitmap.is_invalid();
        let previous_bitmap = buffered.then(|| SelectObject(mem, HGDIOBJ(bitmap.0)));
        (mem, bitmap, buffered, previous_bitmap)
    };
    let hdc = if buffered { mem } else { screen };
    if buffered {
        let r = ps.rcPaint;
        // SAFETY: restrict drawing on the temporary DC to the dirty bounds.
        unsafe { windows::Win32::Graphics::Gdi::IntersectClipRect(mem, r.left, r.top, r.right, r.bottom); }
    }

    paint_list(hwnd, st, hdc, rc, ps.rcPaint);

    // SAFETY: copies `mem` to the paint DC while the bitmap is still selected
    // into it, then puts `mem`'s original bitmap back, so the off-screen
    // bitmap is no longer selected when it and `mem` are deleted.
    unsafe {
        if buffered {
            let dirty = ps.rcPaint;
            let _ = BitBlt(screen, dirty.left, dirty.top, dirty.right - dirty.left, dirty.bottom - dirty.top,
                mem, dirty.left, dirty.top, SRCCOPY);
        }
        if let Some(previous) = previous_bitmap {
            SelectObject(mem, previous);
        }
        if !bitmap.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
        }
        if !mem.is_invalid() {
            let _ = DeleteDC(mem);
        }
    }

    // SAFETY: completes the matching BeginPaint above.
    unsafe { let _ = EndPaint(hwnd, &ps); }
}

pub(super) fn sync_details_lists(hwnd: HWND, st: St) {
    // SAFETY: `st` came from state_of (St's invariant). The borrow ends with
    // this block: Rows::update returns owned Refresh values, so nothing
    // points into the state while the list views are messaged below.
    let updates = unsafe {
        let state = &mut *st.0;
        let row = state.selected.first().and_then(|id| state.model.row(*id));
        let (peers, trackers) = match state.details_tab {
            DetailsTab::Peers => (row.map(|row| (row.id, &row.peers)), None),
            DetailsTab::Trackers => (None, row.map(|row| (row.id, &row.trackers))),
            _ => (None, None),
        };
        [state.shown_peers.update(peers), state.shown_trackers.update(trackers)]
    };
    for (kind, update) in List::ALL.into_iter().zip(updates) {
        if let (Some(update), Some(list)) = (update, kind.control(hwnd)) {
            details_list::refresh(list, hwnd, update);
        }
    }
}

/// Draw the header, the visible rows, the scroll marker and the piece map onto
/// `hdc`, which covers the whole client area `rc`.
pub(super) fn paint_list(hwnd: HWND, st: St, hdc: HDC, rc: RECT, dirty: RECT) {
    // SAFETY: `st` came from state_of (St's invariant). This function only
    // draws on `hdc` with GDI and sends no window message, so nothing can
    // re-enter the window procedure while `state` is alive.
    let state = unsafe { &mut *st.0 };
    let dpi = dpi_of(hwnd);
    let toolbar_bottom = scale(TOOLBAR_HEIGHT, dpi);
    let toolbar = RECT { bottom: toolbar_bottom, ..rc };
    let status = RECT { top: rc.bottom - scale(STATUS_HEIGHT, dpi), ..rc };
    let separator = RECT { top: toolbar_bottom - 1, ..toolbar };
    // SAFETY: fills and text settings on `hdc`, the paint (or off-screen) DC
    // the caller holds for this paint; every RECT is a live local.
    unsafe {
        FillRect(hdc, &rc, theme_brush(hdc, COLOR_WINDOW));
        FillRect(hdc, &toolbar, theme_brush(hdc, COLOR_BTNFACE));
        FillRect(hdc, &status, theme_brush(hdc, COLOR_BTNFACE));
        FillRect(hdc, &separator, theme_brush(hdc, COLOR_BTNSHADOW));

        SetBkMode(hdc, BACKGROUND_MODE(1));
        SetTextColor(hdc, win_color(COLOR_WINDOWTEXT));
    }

    // Every metric is scaled by the window's DPI (FR-46).
    let row_h = scale(ROW_H, dpi);
    let header_h = scale(HEADER_H, dpi);
    let pad = scale(EDGE_PAD, dpi);
    let pane = state.pane(rc, dpi);
    let rows_top = state.top(dpi);
    let visible = rows_that_fit(pane.top, rows_top, row_h);
    let total = state.view.indices.len();
    // Rows can disappear between frames, so the scroll position is re-clamped
    // here rather than trusted.
    state.scroll = clamp_scroll(state.scroll, total, visible);
    let mut expanded=Vec::new();
    let extra=state.model.plugins.column.filter(|_|!state.compact);
    let columns: &[Column] = if let Some(title)=extra {
        expanded.extend_from_slice(&COLUMNS);
        expanded.push(col(title,92,false));
        &expanded
    }else if state.compact {&COMPACT_COLUMNS}else{&COLUMNS};
    let widths = column_widths(columns, (rc.right - rc.left) - pad * 2, dpi);

    // The list is drawn with the window's DPI-correct font, so text and
    // columns stay in proportion at 125%, 150% and 200% (FR-46).
    // SAFETY: selects the window's font into `hdc`; the previous font is put
    // back at the end of this function, before the caller releases the DC.
    let previous_font = state.font.map(|font| unsafe { SelectObject(hdc, HGDIOBJ(font.0)) });

    // Column header, occupying its own band above the rows, with a rule under
    // it so it reads as a header.
    draw_cells(hdc, rc.left + pad, rows_top - header_h, header_h, columns, &widths, &header_cells(columns), dpi, None);
    let rule = RECT { left: rc.left, top: rows_top - 1, right: rc.right, bottom: rows_top };
    // SAFETY: a fill on the caller's DC from a live RECT.
    unsafe { FillRect(hdc, &rule, theme_brush(hdc, COLOR_BTNSHADOW)) };

    if state.view.loaded && total == 0 {
        let mid = (rows_top + pane.top) / 2;
        let empty = state.model.torrents.is_empty();
        let lines = if empty {
            ["Add your first torrent", "Drop a .torrent file here or paste a magnet link with Ctrl+V."]
        } else {
            ["No torrents match your filters", ""]
        };
        for (i, line) in lines.iter().enumerate().filter(|(_, line)| !line.is_empty()) {
            let top = mid - scale(if empty { 38 } else { 26 }, dpi) + i as i32 * scale(22, dpi);
            let mut bounds = RECT { top, bottom: top + scale(21, dpi), ..rc };
            let mut text: Vec<_> = line.encode_utf16().collect();
            // SAFETY: local text and rectangle on the current paint DC.
            unsafe { DrawTextW(hdc, &mut text, &mut bounds, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX) };
        }
    }
    // The visible rows, from the scroll position down to the list's bottom.
    let mut y = rows_top;
    for row in state.visible_rows().skip(state.scroll).take(visible) {
        if y >= dirty.bottom { break; }
        if y + row_h <= dirty.top {
            y += row_h;
            continue;
        }
        let selected = state.selected.contains(&row.id);
        let hovered = state.hover == Some(row.id);
        let band = RECT { left: rc.left, top: y, right: rc.right, bottom: y + row_h };
        // The row background goes down first, so the text is drawn on top of
        // it rather than hidden under it.
        // SAFETY: fills and a text colour on the caller's DC from live RECTs.
        unsafe {
            let text_colour = if selected {
                // A real selection bar, with the text drawn in the highlight
                // colour; otherwise light text on the window colour is unreadable.
                FillRect(hdc, &band, theme_brush(hdc, COLOR_HIGHLIGHT));
                win_color(COLOR_HIGHLIGHTTEXT)
            } else {
                if hovered {
                    FillRect(hdc, &band, theme_brush(hdc, COLOR_BTNFACE));
                }
                win_color(COLOR_WINDOWTEXT)
            };
            SetTextColor(hdc, text_colour);
        }
        let mut cells=row_cells(row,state.compact);
        if extra.is_some(){cells.push(state.model.plugins.cells.get(&row.id).cloned().unwrap_or_default());}
        draw_cells(hdc,rc.left+pad,y,row_h,columns,&widths,&cells,dpi,Some((row.state, selected)));
        // The progress bars, drawn over the cells the text pass left empty.
        let mut x = rc.left + pad;
        for (column, w) in columns.iter().zip(widths.iter()) {
            if column.bar {
                let cell = RECT { left: x, top: y, right: x + w, bottom: y + row_h };
                paint_progress_bar(hdc, cell, row, dpi);
            }
            x += w;
        }
        y += row_h;
    }
    // SAFETY: a text colour on the caller's DC.
    unsafe { SetTextColor(hdc, win_color(COLOR_WINDOWTEXT)) };

    // A slim scroll marker on the right when there are more rows than fit, so
    // the rows past the bottom are not a secret.
    if total > visible && visible > 0 {
        let track_top = rows_top;
        let track_h = (visible as i32) * row_h;
        let thumb_h = (track_h * visible as i32 / total as i32).max(scale(12, dpi));
        let span = (total - visible) as i32;
        let thumb_top = track_top + (track_h - thumb_h) * state.scroll as i32 / span.max(1);
        let thumb = RECT {
            left: rc.right - scale(4, dpi),
            top: thumb_top,
            right: rc.right - scale(1, dpi),
            bottom: thumb_top + thumb_h,
        };
        // SAFETY: a fill on the caller's DC from a live RECT.
        unsafe { FillRect(hdc, &thumb, theme_brush(hdc, COLOR_BTNSHADOW)) };
    }

    if dirty.bottom > pane.top { paint_details(hdc, state, pane, dpi); }
    if let Some(previous) = previous_font {
        // SAFETY: puts back the font that was in `hdc` before this function
        // selected the window's font.
        unsafe { SelectObject(hdc, previous) };
    }
}

pub(super) fn paint_details(hdc: HDC, state: &mut AppState, pane: RECT, dpi: i32) {
    let header = RECT { bottom: pane.top + scale(DETAILS_TAB_HEIGHT, dpi), ..pane };
    let rule = RECT { top: header.bottom - 1, ..header };
    // SAFETY: fills on the caller's DC from live RECTs.
    unsafe {
        FillRect(hdc, &header, theme_brush(hdc, COLOR_BTNFACE));
        FillRect(hdc, &rule, theme_brush(hdc, COLOR_BTNSHADOW));
    }

    let content = state.content(pane, dpi);
    let row = state.selected.first().and_then(|id| state.model.row(*id));
    if let Some(row) = row {
        let mut rate: Vec<_> = format!("Torrent download  {}", TorrentRow::human_speed(row.download_rate))
            .encode_utf16()
            .collect();
        let mut bounds = RECT {
            left: pane.left + scale(2 * EDGE_PAD + 8 + DETAILS_TAB_WIDTH * DETAILS_TABS.len() as i32, dpi),
            right: pane.right - scale(EDGE_PAD, dpi),
            bottom: rule.top,
            ..header
        };
        // SAFETY: draws on the caller's DC; `rate` is a non-empty buffer whose
        // length DrawTextW is given, and `bounds` is a live RECT.
        unsafe {
            SetTextColor(hdc, win_color(COLOR_WINDOWTEXT));
            DrawTextW(hdc, &mut rate, &mut bounds,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
        }
    }
    let message = match (state.details_tab, row) {
        (_, None) if state.view.indices.is_empty() => return,
        (_, None) => "Select a torrent to see its details.",
        (DetailsTab::PieceGraph, Some(row)) if row.piece_states.is_empty() || row.piece_count == 0 => {
            unavailable(row, "Piece data is unavailable.")
        }
        (DetailsTab::PieceGraph, Some(row)) => {
            let map = RECT {
                bottom: (content.bottom - scale(MIN_SPEED_GRAPH_HEIGHT, dpi))
                    .max(content.top + scale(crate::piece_map::MAP_LABEL_HEIGHT + EDGE_PAD, dpi)
                        + crate::piece_map::MAX_CELL + crate::piece_map::CELL_GAP),
                ..content
            };
            let graph_top = paint_piece_map(hdc, row, map, dpi);
            paint_speed_graph(
                hdc,
                row.id,
                &state.speed_history,
                RECT { top: graph_top, ..content },
                dpi,
            );
            return;
        }
        (DetailsTab::TorrentContents, Some(row)) if row.files.is_empty() => unavailable(row, "File metadata is unavailable."),
        (DetailsTab::TorrentContents, Some(row)) => {
            if let Some(view) = FileTreeViewport::new(content, dpi, state.compact) {
                state.file_tree.sync(&row.files);
                paint_file_tree(hdc, row, &mut state.file_tree, view, dpi);
            }
            return;
        }
        (DetailsTab::Peers, Some(row)) if row.peers.is_empty() => "No connected peers.",
        (DetailsTab::Peers, Some(_)) => return,
        (DetailsTab::Trackers, Some(row)) if row.trackers.is_empty() => "No trackers.",
        (DetailsTab::Trackers, Some(_)) => return,
    };
    for (i, part) in message.lines().filter(|l| !l.is_empty()).enumerate() {
        let mut text: Vec<_> = part.encode_utf16().collect();
        let top = content.top + i as i32 * scale(ROW_H, dpi);
        let mut line = RECT { left: content.left + scale(EDGE_PAD, dpi), top,
            bottom: (top + scale(ROW_H, dpi)).min(content.bottom), ..content };
        // SAFETY: local nonempty text and bounds on the current paint DC.
        unsafe {
            SetTextColor(hdc, win_color(COLOR_WINDOWTEXT));
            DrawTextW(hdc, &mut text, &mut line, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
        }
    }
}

fn unavailable<'a>(row: &'a TorrentRow, fallback: &'a str) -> &'a str {
    match row.state {
        UiState::Metadata => "Fetching torrent metadata\nFile names and piece progress will appear when a peer provides the metadata.",
        UiState::Paused => "Paused · Choose Start to resume fetching metadata.",
        UiState::Error => row.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or(fallback),
        _ => fallback,
    }
}

/// The text colour for an unselected row: red for a problem, grey for a
/// torrent the user parked, the normal text colour otherwise.
pub(super) fn row_text_colour(state: UiState) -> COLORREF {
    if crate::theme::high_contrast() { return win_color(COLOR_WINDOWTEXT); }
    if state.is_problem() {
        if dark_theme() { rgb(255, 137, 126) } else { rgb(196, 43, 28) }
    } else if state.is_idle() {
        win_color(COLOR_GRAYTEXT)
    } else {
        win_color(COLOR_WINDOWTEXT)
    }
}

/// The fill colour of a row's progress bar, by state. Light enough that the
/// percentage drawn on it in the normal text colour stays readable.
pub(super) fn bar_colour(state: UiState) -> COLORREF {
    if crate::theme::high_contrast() { return win_color(COLOR_HIGHLIGHT); }
    if dark_theme() {
        return match state {
            UiState::Downloading => rgb(32, 84, 132),
            UiState::Seeding | UiState::Done => rgb(40, 103, 63),
            UiState::Error => rgb(130, 54, 50),
            UiState::Checking | UiState::Metadata => rgb(108, 76, 32),
            UiState::Paused | UiState::Queued | UiState::Stopped => rgb(74, 76, 83),
        };
    }
    match state {
        UiState::Downloading => rgb(110, 180, 240),
        UiState::Seeding | UiState::Done => rgb(120, 200, 120),
        UiState::Error => rgb(235, 130, 120),
        UiState::Checking | UiState::Metadata => rgb(240, 200, 110),
        UiState::Paused | UiState::Queued | UiState::Stopped => rgb(200, 200, 200),
    }
}

/// Draw one progress bar inside `cell`, with the percentage centred on it
/// (FR-44).
pub(super) fn paint_progress_bar(hdc: HDC, cell: RECT, row: &TorrentRow, dpi: i32) {
    let inset = scale(3, dpi);
    let bar = RECT {
        left: cell.left + scale(2, dpi),
        top: cell.top + inset,
        right: cell.right - scale(6, dpi),
        bottom: cell.bottom - inset,
    };
    if bar.right <= bar.left || bar.bottom <= bar.top {
        return;
    }
    let fraction = row.fraction.clamp(0.0, 1.0);
    let filled = ((bar.right - bar.left) as f32 * fraction).round() as i32;
    let mut text_rc = bar;
    let mut buf: Vec<u16> = row.percent().encode_utf16().collect();
    // SAFETY: draws on the caller's DC. The fill brush is created here, used
    // for one FillRect and never selected into the DC, so deleting it right
    // after is fine. `buf` holds the percentage text (never empty) and
    // DrawTextW is given its length; `text_rc` is a live RECT. The text
    // colour is restored before returning.
    unsafe {
        FillRect(hdc, &bar, theme_brush(hdc, COLOR_WINDOW));
        if filled > 0 {
            let fill = RECT { right: bar.left + filled, ..bar };
            let brush = CreateSolidBrush(bar_colour(row.state));
            FillRect(hdc, &fill, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
        FrameRect(hdc, &bar, theme_brush(hdc, COLOR_BTNSHADOW));

        // Draw over the normal background first. High contrast uses its
        // paired foreground over the filled part of the bar.
        let previous = SetTextColor(hdc, win_color(COLOR_WINDOWTEXT));
        DrawTextW(
            hdc,
            &mut buf,
            &raw mut text_rc,
            DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0),
        );
        if crate::theme::high_contrast() && filled > 0 {
            use windows::Win32::Graphics::Gdi::{SaveDC, RestoreDC, IntersectClipRect};
            let saved = SaveDC(hdc);
            if saved != 0 {
                IntersectClipRect(hdc, bar.left, bar.top, bar.left + filled, bar.bottom);
                SetTextColor(hdc, win_color(COLOR_HIGHLIGHTTEXT));
                DrawTextW(hdc, &mut buf, &mut text_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                let _ = RestoreDC(hdc, saved);
            }
        }
        SetTextColor(hdc, previous);
    }
}

/// The header text of each column.
pub(super) fn header_cells(columns: &[Column]) -> Vec<String> {
    columns.iter().map(|c| c.header.to_string()).collect()
}

fn middle_ellipsis(text: &str, fits: impl Fn(&[u16]) -> bool) -> Vec<u16> {
    let full: Vec<_> = text.encode_utf16().collect();
    if fits(&full) { return full; }
    let chars: Vec<_> = text.chars().collect();
    let candidate = |n: usize| {
        let mut result: String = chars[..n / 2].iter().collect();
        result.push('…');
        result.extend(&chars[chars.len() - n.div_ceil(2)..]);
        result.encode_utf16().collect::<Vec<_>>()
    };
    let (mut lo, mut hi) = (0, chars.len());
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if fits(&candidate(mid)) { lo = mid; } else { hi = mid; }
    }
    candidate(lo)
}

/// Draw one row's cells at their column positions.
///
/// Drawing cell by cell (rather than padding one string) keeps the columns in
/// proportion to the window's DPI; a character-counted layout would run past
/// the right edge at 150% and 200% (FR-46). For torrent rows, progress-bar
/// columns are left empty for [`paint_progress_bar`].
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_cells(
    hdc: HDC,
    left: i32,
    top: i32,
    height: i32,
    columns: &[Column],
    widths: &[i32],
    cells: &[String],
    dpi: i32,
    row: Option<(UiState, bool)>,
) {
    let gap = scale(5, dpi);
    let mut x = left;
    for (index, ((column, width), text)) in columns.iter().zip(widths.iter()).zip(cells.iter()).enumerate() {
        let width = *width;
        // An empty cell is skipped rather than drawn: an empty Vec's pointer
        // is dangling, and DrawTextW dereferences it even for a zero count.
        if !(row.is_some() && column.bar) && !text.is_empty() {
            let mut cell = RECT {
                left: x,
                top,
                right: x + width - if column.right && columns.get(index + 1).is_some_and(|next| !next.right && !next.bar) { scale(12, dpi) } else { gap },
                bottom: top + height,
            };
            let mut previous = None;
            if index == 1 {
                if let Some((state, selected)) = row {
                    let color = if selected { win_color(COLOR_HIGHLIGHTTEXT) } else { row_text_colour(state) };
                    // SAFETY: restore the caller's text colour after this cell.
                    previous = Some(unsafe { SetTextColor(hdc, color) });
                    if state == UiState::Paused {
                        let size = scale(14, dpi);
                        icons::draw(hdc, icons::PAUSE, x, top + (height - size) / 2, size, color);
                        cell.left += size + scale(4, dpi);
                    }
                }
            }
            let mut buf = if column.flex {
                middle_ellipsis(text, |candidate| {
                    let mut size = SIZE::default();
                    // SAFETY: measured with the same font used to draw the cell.
                    unsafe { GetTextExtentPoint32W(hdc, candidate, &mut size) }.as_bool() && size.cx <= cell.right - cell.left
                })
            } else { text.encode_utf16().collect() };
            let align = if column.bar {
                DT_CENTER.0
            } else if column.right {
                DT_RIGHT.0
            } else {
                DT_LEFT.0
            };
            // SAFETY: draws on the caller's DC. `buf` is the cell's text,
            // non-empty as checked above, and DrawTextW is given its length;
            // `cell` is a live RECT.
            unsafe {
                DrawTextW(
                    hdc,
                    &mut buf,
                    &raw mut cell,
                    DRAW_TEXT_FORMAT(
                        align | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0 | DT_NOPREFIX.0,
                    ),
                );
                if let Some(old) = previous { SetTextColor(hdc, old); }
            }
        }
        x += width;
    }
}

pub(super) const FILE_COLUMNS: [Column; 4] = [
    flex_col("Files", 32),
    col("Size", 96, true),
    col("Progress", 96, true),
    col("Priority", 122, false),
];

pub(super) struct FileTreeViewport {
    pub(super) left: i32,
    pub(super) track_left: i32,
    pub(super) right: i32,
    pub(super) header_top: i32,
    pub(super) row_h: i32,
    pub(super) rows: usize,
}

pub(super) struct FileTreeScrollbar {
    pub(super) track: RECT,
    pub(super) thumb: RECT,
    pub(super) last: usize,
}

impl FileTreeScrollbar {
    pub(super) fn scroll_at(&self, thumb_top: i32) -> usize {
        let travel = (self.track.bottom - self.track.top) - (self.thumb.bottom - self.thumb.top);
        let offset = (thumb_top - self.track.top).clamp(0, travel) as u64;
        ((offset * self.last as u64 + travel as u64 / 2) / travel as u64) as usize
    }
}

impl FileTreeViewport {
    pub(super) fn new(content: RECT, dpi: i32, dense: bool) -> Option<Self> {
        let pad = scale(EDGE_PAD, dpi);
        let left = content.left + pad;
        let right = content.right - pad;
        let track_left = right - scale(16, dpi);
        let header_top = content.top;
        let row_h = scale(if dense { 16 } else { FILE_ROW_HEIGHT }, dpi).max(1);
        let rows = rows_that_fit(content.bottom, header_top + row_h, row_h);
        let min_width: i32 = FILE_COLUMNS.iter().map(|column| scale(column.width, dpi)).sum();
        if rows == 0 || track_left - left < min_width {
            return None;
        }
        Some(Self {
            left,
            track_left,
            right,
            header_top,
            row_h,
            rows,
        })
    }

    pub(super) fn rows_top(&self) -> i32 {
        self.header_top + self.row_h
    }

    pub(super) fn bottom(&self) -> i32 {
        self.rows_top() + self.rows as i32 * self.row_h
    }

    pub(super) fn widths(&self, dpi: i32) -> Vec<i32> {
        column_widths(&FILE_COLUMNS, self.track_left - self.left, dpi)
    }

    pub(super) fn scrollbar(&self, tree: &FileTree, dpi: i32) -> Option<FileTreeScrollbar> {
        let last = tree.len().checked_sub(self.rows).filter(|&last| last > 0)?;
        let track = RECT {
            left: self.track_left + scale(2, dpi),
            top: self.rows_top(),
            right: self.right - scale(2, dpi),
            bottom: self.bottom(),
        };
        let track_h = track.bottom - track.top;
        if track_h < 2 {
            return None;
        }
        let thumb_h = ((track_h as u64 * self.rows as u64 / tree.len() as u64) as i32)
            .clamp(scale(12, dpi).min(track_h - 1).max(1), track_h - 1);
        let travel = (track_h - thumb_h) as u64;
        let thumb_top = track.top + (travel * tree.scroll.min(last) as u64 / last as u64) as i32;
        let thumb = RECT { top: thumb_top, bottom: thumb_top + thumb_h, ..track };
        Some(FileTreeScrollbar { track, thumb, last })
    }

    pub(super) fn row_indent(depth: usize, name_width: i32, dpi: i32) -> i32 {
        depth.saturating_mul(scale(16, dpi) as usize).min(name_width as usize / 2) as i32
    }

    pub(super) fn click(&self, tree: &mut FileTree, point: POINT, dpi: i32, ctrl: bool, shift: bool) -> Option<i32> {
        let POINT { x, y } = point;
        if y < self.rows_top() || y >= self.bottom() || x < self.left || x >= self.right {
            return None;
        }
        tree.scroll = clamp_scroll(tree.scroll, tree.len(), self.rows);
        let index = tree.scroll + ((y - self.rows_top()) / self.row_h) as usize;
        if x >= self.track_left {
            let scrollbar = self.scrollbar(tree, dpi)?;
            if y >= scrollbar.thumb.top && y < scrollbar.thumb.bottom {
                return Some(y - scrollbar.thumb.top);
            }
            let half_thumb = (scrollbar.thumb.bottom - scrollbar.thumb.top) / 2;
            tree.scroll = scrollbar.scroll_at(y - half_thumb);
        } else if let Some(entry) = tree.entry(index) {
            let glyph = self.left + Self::row_indent(entry.depth, self.widths(dpi)[0], dpi);
            if !ctrl && !shift && entry.file.is_none() && (glyph..glyph + scale(16, dpi)).contains(&x) {
                tree.toggle_folder(index);
                tree.scroll = clamp_scroll(tree.scroll, tree.len(), self.rows);
            } else {
                tree.select_row(index, ctrl, shift);
            }
        }
        None
    }
}

pub(super) fn selected_file_tree(hwnd: HWND, state: &mut AppState, dpi: i32) -> Option<FileTreeViewport> {
    if state.details_tab != DetailsTab::TorrentContents {
        return None;
    }
    let id = state.selected.first().copied()?;
    let row = state.model.row(id)?;
    if row.files.is_empty() {
        return None;
    }
    let mut client = RECT::default();
    // SAFETY: `client` is a live RECT for GetClientRect to fill; a stale
    // window handle makes the call fail, which returns None.
    unsafe { GetClientRect(hwnd, &mut client) }.ok()?;
    let view = FileTreeViewport::new(state.content(state.pane(client, dpi), dpi), dpi, state.compact)?;
    state.file_tree.sync(&row.files);
    Some(view)
}

/// Draw the pieces and block progress, returning the bottom of the content.
pub(super) fn paint_piece_map(hdc: HDC, row: &TorrentRow, bounds: RECT, dpi: i32) -> i32 {
    let RECT { left, top, right, bottom } = bounds;
    let label_h = scale(crate::piece_map::MAP_LABEL_HEIGHT, dpi);
    let pad = scale(EDGE_PAD, dpi);
    let grid_width = right - left - 2 * pad;
    let pieces = row.piece_count as usize;
    let (cell, per_row) = crate::piece_map::grid_layout(pieces, grid_width);
    let grid_top = top + label_h + pad;
    if cell == 0 || row.piece_states.is_empty() {
        return top;
    }
    let detail = crate::piece_map::detail_blocks(row);
    let detail_gap = scale(crate::piece_map::DETAIL_GAP, dpi);
    let detail_h = scale(crate::piece_map::DETAIL_HEIGHT, dpi);
    let count_h = scale(crate::piece_map::ACTIVE_COUNT_HEIGHT, dpi);
    let pitch = cell + crate::piece_map::CELL_GAP;
    let grid_room = bottom - grid_top;
    let detail_room = detail_gap + detail_h + count_h;
    let grid_room = if detail.is_some() && grid_room >= pitch + detail_room {
        grid_room - detail_room
    } else {
        grid_room
    };
    let visible_rows = (grid_room / pitch).max(0) as usize;
    let cells = crate::piece_map::grid_cell_count(pieces, per_row).min(visible_rows * per_row);
    if cells == 0 {
        return top;
    }
    let grid_bottom = grid_top + cells.div_ceil(per_row) as i32 * pitch;
    let text_format = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;

    // Keep both progress figures ahead of the name and reserve room for the key.
    let caption = crate::piece_map::caption(row);
    let mut buf: Vec<u16> = caption.encode_utf16().collect();
    let mut label = RECT {
        left: left + pad,
        top,
        right: right - scale(260, dpi),
        bottom: top + label_h,
    };
    // SAFETY: draws on the caller's DC; `buf` is the caption (never empty)
    // and DrawTextW is given its length; `label` is a live RECT.
    unsafe {
        // The list may have left the text colour as the selection highlight's, which
        // is light; on the window background that would be unreadable, so the
        // panel's own text is set explicitly rather than inherited.
        SetTextColor(hdc, win_color(COLOR_WINDOWTEXT));
        DrawTextW(hdc, &mut buf, &raw mut label, text_format);
    }

    // Three brushes, created once: one per cell state. Creating a brush per
    // cell would be tens of thousands of GDI objects for a large torrent.
    // SAFETY: the brushes are created here and only passed to FillRect,
    // never selected into the DC. `have` and `missing` are deleted once the
    // grid is drawn; `active` is kept for the detail bar below and deleted at
    // the end of this function.
    let active = unsafe {
        let contrast = crate::theme::high_contrast();
        let have = CreateSolidBrush(if contrast { win_color(COLOR_WINDOWTEXT) } else { rgb(58, 122, 62) });
        let active = CreateSolidBrush(if contrast { win_color(COLOR_HIGHLIGHT) } else { rgb(58, 96, 150) });
        let missing = CreateSolidBrush(win_color(COLOR_BTNFACE));

        for (i, (name, brush)) in [("Complete", have), ("Active", active), ("Missing", missing)].into_iter().enumerate() {
            let x = label.right + scale(86 * i as i32, dpi);
            let swatch = RECT { left: x, top: top + scale(3, dpi), right: x + scale(10, dpi), bottom: top + scale(13, dpi) };
            FillRect(hdc, &swatch, brush);
            FrameRect(hdc, &swatch, theme_brush(hdc, COLOR_BTNSHADOW));
            let mut area = RECT { left: swatch.right + scale(4, dpi), right: x + scale(85, dpi), ..label };
            let mut text: Vec<_> = name.encode_utf16().collect();
            DrawTextW(hdc, &mut text, &mut area, text_format);
        }
        for index in 0..cells {
            let Some((cx, cy)) =
                crate::piece_map::cell_rect(index as u32, cell, per_row, left + pad, grid_top)
            else {
                break;
            };
            let (completed, total, is_active) = crate::piece_map::cell_progress(row, index, cells);
            let r = RECT {
                left: cx,
                top: cy,
                right: cx + cell,
                bottom: cy + cell,
            };
            let brush = if completed == total {
                have
            } else if is_active {
                active
            } else {
                missing
            };
            FillRect(hdc, &r, brush);
            if cell > 1 && completed > 0 && completed < total {
                let filled = (cell as u64 * completed as u64).div_ceil(total as u64) as i32;
                let done = RECT {
                    right: cx + filled.min(cell - 1),
                    ..r
                };
                FillRect(hdc, &done, have);
            }
        }
        // `have` and `missing` are finished with, so they are deleted here.
        // `active` is deliberately kept: the detail bar below fills its track
        // with it, and a deleted brush would draw nothing there.
        let _ = DeleteObject(HGDIOBJ(missing.0));
        let _ = DeleteObject(HGDIOBJ(have.0));
        active
    };

    // The block detail line for the first piece still arriving, so a download in
    // progress shows sub-piece progress rather than one binary state.
    let next_top = grid_bottom + detail_gap;
    let mut content_bottom = grid_bottom;
    if let Some((text, (held, total))) = crate::piece_map::detail_line(row)
        .zip(detail)
        .filter(|_| next_top + detail_h <= bottom)
    {
        let mut buf: Vec<u16> = text.encode_utf16().collect();
        let text_left = left + pad;
        let text_right = text_left + grid_width / 2;
        let mut line = RECT {
            left: text_left,
            top: next_top,
            right: text_right,
            bottom: next_top + detail_h,
        };
        let bar_h = scale(DETAIL_BAR_H, dpi);
        let bar_top = next_top + (detail_h - bar_h) / 2;
        let track = RECT {
            left: text_right + pad,
            top: bar_top,
            right: right - pad,
            bottom: bar_top + bar_h,
        };
        // SAFETY: draws on the caller's DC. `buf` is the detail line (never
        // empty) and DrawTextW is given its length; the RECTs are live
        // locals; `active` is still alive, as it is deleted only below.
        unsafe {
            DrawTextW(hdc, &mut buf, &raw mut line, text_format);
            if track.right > track.left {
                FillRect(hdc, &track, theme_brush(hdc, COLOR_BTNFACE));
                let filled = ((track.right - track.left) as u64 * held.min(total) as u64
                    / total as u64) as i32;
                let done = RECT {
                    right: track.left + filled,
                    ..track
                };
                FillRect(hdc, &done, active);
            }
        }

        let count_top = next_top + detail_h;
        content_bottom = count_top;
        if count_top + count_h <= bottom {
            let mut buf: Vec<u16> = crate::piece_map::active_count_label(row).encode_utf16().collect();
            let mut label = RECT {
                left: text_left,
                top: count_top,
                right: right - pad,
                bottom: count_top + count_h,
            };
            // SAFETY: draws on the caller's DC; `buf` is the count label
            // (never empty) and DrawTextW is given its length; `label` is a
            // live RECT.
            unsafe { DrawTextW(hdc, &mut buf, &raw mut label, text_format) };
            content_bottom = label.bottom;
        }
    }

    // `active` was created for the grid above and the detail bar has
    // finished with it. Deleting it here is what keeps a repaint loop from
    // leaking one GDI object per frame.
    // SAFETY: `active` was never selected into a DC and is not used after
    // this.
    let _ = unsafe { DeleteObject(HGDIOBJ(active.0)) };
    content_bottom
}

pub(super) fn paint_speed_graph(hdc: HDC, torrent: i64, history: &SpeedHistory, bounds: RECT, dpi: i32) {
    let pad = scale(EDGE_PAD, dpi);
    let legend = RECT {
        left: bounds.left + pad,
        top: bounds.top + pad,
        right: bounds.right - pad,
        bottom: bounds.top + pad + scale(18, dpi),
    };
    let plot = RECT {
        top: legend.bottom,
        bottom: bounds.bottom - pad,
        ..legend
    };
    if plot.right - plot.left < 3 || plot.bottom - plot.top < 3 {
        return;
    }

    let samples = history.recent(torrent, Instant::now());
    let peak = peaks(samples.clone().map(|(_, speeds)| speeds));
    let (download_color, upload_color) = if crate::theme::high_contrast() {
        (win_color(COLOR_WINDOWTEXT), win_color(COLOR_HIGHLIGHT))
    } else if dark_theme() {
        (rgb(111, 183, 255), rgb(104, 207, 142))
    } else {
        (rgb(30, 91, 170), rgb(25, 115, 65))
    };
    let third = (legend.right - legend.left) / 3;
    let captions = [
        (format!("Last {} s", HISTORY_WINDOW.as_secs()), win_color(COLOR_WINDOWTEXT)),
        (format!("Download peak {}", TorrentRow::human_speed(peak.download)), download_color),
        (format!("Upload peak {}", TorrentRow::human_speed(peak.upload)), upload_color),
    ];
    for (index, (caption, color)) in captions.into_iter().enumerate() {
        let mut label = RECT {
            left: legend.left + third * index as i32,
            right: legend.left + third * (index as i32 + 1),
            ..legend
        };
        let mut buf: Vec<u16> = caption.encode_utf16().collect();
        // SAFETY: draws on the caller's DC; `buf` is a non-empty caption whose
        // length DrawTextW is given, and `label` is a live RECT.
        unsafe {
            SetTextColor(hdc, color);
            DrawTextW(hdc, &mut buf, &mut label, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
        }
    }

    // SAFETY: a fill and a frame on the caller's DC from a live RECT.
    unsafe {
        FillRect(hdc, &plot, theme_brush(hdc, COLOR_BTNFACE));
        FrameRect(hdc, &plot, theme_brush(hdc, COLOR_BTNSHADOW));
    }
    if peak.download == 0 && peak.upload == 0 {
        let mut area = plot;
        let mut text: Vec<_> = format!("No transfer activity in the last {} seconds", HISTORY_WINDOW.as_secs()).encode_utf16().collect();
        // SAFETY: local nonempty label and bounds on the caller's DC.
        unsafe {
            SetTextColor(hdc, win_color(COLOR_WINDOWTEXT));
            DrawTextW(hdc, &mut text, &mut area, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
        }
        return;
    }
    let start_x = plot.left + 1;
    let end_x = plot.right - 2;
    let base_y = plot.bottom - 2;
    let height = base_y - plot.top - 1;
    let max_speed = peak.download.max(peak.upload).max(1);
    let y_at = |speed| base_y - (speed as f64 / max_speed as f64 * f64::from(height)).round() as i32;

    let stroke = |style, width, color, points: &[POINT]| {
        // SAFETY: the pen is created here and selected into the caller's DC
        // only for this Polyline, then the previous pen is put back before
        // the pen is deleted. `points` is a live slice whose length Polyline
        // is given.
        unsafe {
            let pen = CreatePen(style, width, color);
            if !pen.is_invalid() {
                let previous = SelectObject(hdc, pen);
                let _ = Polyline(hdc, points);
                SelectObject(hdc, previous);
                let _ = DeleteObject(pen);
            }
        }
    };
    // GDI's dashed pen needs a one-pixel width.
    let draw_peak = |speed, color| {
        if speed > 0 {
            let y = y_at(speed);
            stroke(PS_DASH, 1, color, &[POINT { x: start_x, y }, POINT { x: end_x, y }]);
        }
    };
    if y_at(peak.download) == y_at(peak.upload) && peak.download > 0 && peak.upload > 0 {
        draw_peak(peak.download, win_color(COLOR_GRAYTEXT));
    } else {
        draw_peak(peak.download, download_color);
        draw_peak(peak.upload, upload_color);
    }

    for (download, color) in [(true, download_color), (false, upload_color)] {
        let mut points: Vec<_> = samples.clone().map(|(age, speed)| {
            let fraction = age.as_secs_f64() / HISTORY_WINDOW.as_secs_f64();
            let rate = if download { speed.download } else { speed.upload };
            POINT {
                x: end_x - (fraction * f64::from(end_x - start_x)).round() as i32,
                y: y_at(rate),
            }
        }).collect();
        if let [point] = points.as_slice() {
            points.push(POINT { x: (point.x - 1).max(start_x), y: point.y });
        }
        if points.len() >= 2 {
            stroke(PS_SOLID, 1, color, &points);
        }
    }
}

pub(super) fn paint_file_tree(
    hdc: HDC,
    row: &TorrentRow,
    tree: &mut FileTree,
    view: FileTreeViewport,
    dpi: i32,
) {
    tree.sync_priorities(&row.file_priorities);
    let widths = view.widths(dpi);
    let header = RECT {
        left: view.left,
        top: view.header_top,
        right: view.right,
        bottom: view.rows_top(),
    };
    // SAFETY: a fill on the caller's DC from a live RECT.
    unsafe { FillRect(hdc, &header, theme_brush(hdc, COLOR_BTNFACE)) };
    draw_cells(
        hdc, view.left, view.header_top, view.row_h, &FILE_COLUMNS, &widths,
        &header_cells(&FILE_COLUMNS), dpi, None,
    );

    let total = tree.len();
    tree.scroll = clamp_scroll(tree.scroll, total, view.rows);
    let indent_width = scale(16, dpi);
    let icon_size = scale(14, dpi);
    for (line, index) in (tree.scroll..total).take(view.rows).enumerate() {
        let Some(entry) = tree.entry(index) else {
            break;
        };
        let y = view.rows_top() + line as i32 * view.row_h;
        let indent = FileTreeViewport::row_indent(entry.depth, widths[0], dpi);
        let (name, size, progress, priority) = match entry.file {
            Some(file) => {
                let priority = row.file_priority(file);
                (
                entry.name.to_string(),
                TorrentRow::human_bytes(row.file_sizes.get(file).copied().unwrap_or_default()),
                if priority.wanted() {
                    format!("{}%", row.file_progress.get(file).copied().unwrap_or_default())
                } else {
                    "—".to_string()
                },
                priority.as_str().to_string(),
                )
            }
            None => (
                entry.name.to_string(),
                String::new(),
                String::new(),
                tree.row_priority(index).map_or("Mixed", FilePriority::as_str).to_string(),
            ),
        };
        let offset = (indent + indent_width).min(widths[0] - scale(8, dpi));
        let row_widths = [widths[0] - offset, widths[1], widths[2], widths[3]];
        let color = if tree.row_is_selected(index) {
            let band = RECT { left: view.left, top: y, right: view.track_left, bottom: y + view.row_h };
            // SAFETY: a fill on the caller's DC from a live RECT.
            unsafe { FillRect(hdc, &band, theme_brush(hdc, COLOR_HIGHLIGHT)) };
            COLOR_HIGHLIGHTTEXT
        } else {
            COLOR_WINDOWTEXT
        };
        let color = win_color(color);
        if entry.file.is_none() {
            let icon = if entry.collapsed { icons::CHEVRON_RIGHT } else { icons::CHEVRON_DOWN };
            let left = view.left + indent + (indent_width - icon_size) / 2;
            let top = y + (view.row_h - icon_size) / 2;
            icons::draw(hdc, icon, left, top, icon_size, color);
        }
        // SAFETY: sets the text colour of the caller's DC.
        unsafe { SetTextColor(hdc, color) };
        draw_cells(
            hdc, view.left + offset, y, view.row_h, &FILE_COLUMNS, &row_widths,
            &[name, size, progress, priority], dpi, None,
        );
    }

    if let Some(scrollbar) = view.scrollbar(tree, dpi) {
        // SAFETY: fills on the caller's DC from the scrollbar's live RECTs.
        unsafe {
            FillRect(hdc, &scrollbar.track, theme_brush(hdc, COLOR_BTNFACE));
            FillRect(hdc, &scrollbar.thumb, theme_brush(hdc, COLOR_GRAYTEXT));
        }
    }
}

pub(super) fn draw_toolbar_button(hwnd: HWND, st: St, item: &DRAWITEMSTRUCT) -> bool {
    let Some(&(_, label, icon)) = TOOLBAR_BUTTONS.iter().find(|(id, _, _)| *id as u32 == item.CtlID) else {
        return false;
    };
    let dc = item.hDC;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let bg = if pressed { COLOR_HIGHLIGHT } else { COLOR_BTNFACE };
    let fg = if disabled {
        COLOR_GRAYTEXT
    } else if pressed {
        COLOR_HIGHLIGHTTEXT
    } else {
        COLOR_WINDOWTEXT
    };
    let color = win_color(fg);
    let mut text_rect = item.rcItem;
    let dpi = dpi_of(hwnd);
    let flags = DRAW_TEXT_FORMAT(DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0);
    let icon_size = scale(16, dpi);
    let left = text_rect.left + scale(9, dpi);
    let top = text_rect.top + (text_rect.bottom - text_rect.top - icon_size) / 2;
    // SAFETY: draws on `item.hDC`, the DC the system lent for this
    // WM_DRAWITEM; the RECTs are copies of the item's. The fill brushes come
    // from theme_brush and are not selected into the DC.
    unsafe {
        FillRect(dc, &item.rcItem, theme_brush(dc, bg));
        FrameRect(dc, &item.rcItem, theme_brush(dc, COLOR_BTNSHADOW));
        SetBkMode(dc, BACKGROUND_MODE(1));
        SetTextColor(dc, color);
    }
    icons::draw(dc, icon, left, top, icon_size, color);
    text_rect.left = left + icon_size + scale(4, dpi);
    text_rect.right -= scale(4, dpi);
    let mut text: Vec<u16> = label.encode_utf16().collect();
    // SAFETY: `(*st.0).font` is copied out under St's invariant (`st` came
    // from state_of; no reference into the state is kept). The window's font
    // is selected into the item's DC only around DrawTextW and the previous
    // font is put back. `text` is a non-empty button label whose length
    // DrawTextW is given; `text_rect` and `focus` are live RECTs.
    unsafe {
        let old_font = (*st.0).font.map(|font| SelectObject(dc, HGDIOBJ(font.0)));
        DrawTextW(dc, &mut text, &raw mut text_rect, flags | DT_END_ELLIPSIS);
        if let Some(font) = old_font {
            SelectObject(dc, font);
        }
        if item.itemState.0 & ODS_FOCUS.0 != 0 {
            let mut focus = item.rcItem;
            let _ = windows::Win32::Graphics::Gdi::InflateRect(&mut focus, -2, -2);
            let _ = windows::Win32::Graphics::Gdi::DrawFocusRect(dc, &focus);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::sample;

    #[test]
    fn truncated_names_preserve_distinct_endings_and_valid_unicode() {
        let shorten = |s| String::from_utf16(&middle_ellipsis(s, |units| units.len() <= 13)).unwrap();
        assert_eq!(shorten("short"), "short");
        assert_eq!(shorten("📁long-name-01.iso"), "📁long…01.iso");
        assert_eq!(shorten("📁long-name-02.iso"), "📁long…02.iso");
    }

    #[test]
    fn pending_metadata_explains_state_without_guessing_from_peer_count() {
        let mut row = sample(1, "magnet", UiState::Metadata);
        row.connected_peers = 0;
        assert!(unavailable(&row, "unknown").contains("peer provides"));
        row.state = UiState::Paused;
        assert!(unavailable(&row, "unknown").contains("Start"));
        row.state = UiState::Error;
        row.reason = Some("Missing metadata".into());
        assert_eq!(unavailable(&row, "unknown"), "Missing metadata");
        row.state = UiState::Downloading;
        assert_eq!(unavailable(&row, "unknown"), "unknown");
    }
}
