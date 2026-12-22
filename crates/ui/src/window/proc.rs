//! The window procedure, and the keyboard, mouse, drop and copy-data input it handles.

use crate::theme::{dark_theme, refresh_theme, theme_brush, win_color};
use crate::details_list::{self, List};
use crate::model::Command;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, COLOR_WINDOWTEXT, HDC,
    InvalidateRect, SetTextColor,
};
use windows::Win32::Graphics::Gdi::SetBkColor;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT,
    LVN_GETDISPINFOW, NMHDR, NMLVDISPINFOW,
    TCM_GETCURSEL, TCM_SETCURSEL, TCN_SELCHANGE,
};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, VIRTUAL_KEY,
    VK_CONTROL, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{St, COPYDATA_OPEN, DETAILS_TABS, EDGE_PAD, IDM_EDIT_OPEN_FOLDER, IDM_EDIT_REMOVE_DELETE, IDM_EDIT_REMOVE_KEEP, IDM_EDIT_SELECT_ALL, IDM_FILE_ADD, IDM_FILE_ADD_MAGNET, IDM_FILE_PASTE, ID_DETAILS_TABS, ID_STATUS_VPN, MIN_HEIGHT, MIN_WIDTH, TIMER_OPEN_RETRY, TIMER_PLACEMENT, TIMER_REPAINT, VPN_DOWN, VPN_UP, WM_CHECK_DOWNLOAD_DIR, WM_OPEN_PENDING, WM_SHOW_NOTICES, WM_SHOW_UPDATE, WM_SNAPSHOT, WM_TRAY, apply_snapshot, dpi_of, rgb, scale, state_of};
use std::time::Instant;
use super::layout::{create_controls, select_details_tab, layout, apply_font, row_at, ROW_H, clamp_scroll, scroll_to_show, next_selection, list_view, VpnTooltip};
use super::commands::{handle_command, open_folder};
use super::tray::{taskbar_created, add_tray_icon, refresh_tray_tip, remove_tray_icon, show_window, tray_message};
use super::menus::{MENU_HEADINGS, theme_menu_bar, measure_menu_heading, draw_menu_heading, create_menu, enable_torrent_items, show_context_menu, show_file_priority_menu};
use super::open::{queue_open, run_pending_open, warn_without_download_dir, show_notices};
use super::paint::{paint, selected_file_tree, draw_toolbar_button};

/// What closing and minimising do, as set in Settings; the defaults until
/// the first snapshot brings them.
fn window_behaviour(st: super::St) -> underpass_model::WindowBehaviour {
    // SAFETY: `st` is live on the UI thread (St's invariant); the values are
    // copied out.
    unsafe { (*st.0).model.settings.as_ref().map(|s| s.window) }.unwrap_or_default()
}

/// The window procedure.
///
/// # Safety
///
/// Called by Windows for the main window's class, with a message's genuine
/// parameters: for the messages whose LPARAM or WPARAM is a pointer or a
/// handle the system owns (WM_CREATE, WM_NOTIFY, WM_DRAWITEM, WM_COPYDATA,
/// WM_DROPFILES and the rest), it must be the one the system passed.
pub(super) unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the message and its parameters are the genuine ones Windows
    // passed to this procedure (this fn's contract), handed on unchanged.
    let default = || unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    // Explorer restarted and its notification area is empty again, so the
    // icon is put back. If that fails a hidden window is shown, since nothing
    // else would bring it back (FR-48).
    if msg != 0 && msg == taskbar_created() {
        if let Some(st) = state_of(hwnd) {
            // Any icon the shell still holds goes first, or the add fails.
            remove_tray_icon(hwnd);
            // SAFETY: `st` is live on the UI thread (St's invariant). The tip
            // is cloned out: Shell_NotifyIconW waits on Explorer, and messages
            // sent to this window meanwhile are dispatched into it.
            let tip = unsafe { (*st.0).tray_tip.clone() };
            let tray = add_tray_icon(hwnd, &tip);
            // SAFETY: `st` is live on the UI thread (St's invariant); the
            // store ends before ShowWindow, which re-enters the window
            // procedure, and the calls are on this window's own handle.
            unsafe {
                (*st.0).tray = tray;
                if !tray && !IsWindowVisible(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
                }
            }
        }
        return LRESULT(0);
    }
    match msg {
        WM_CREATE => {
            // SAFETY: WM_CREATE's LPARAM is the CREATESTRUCTW the system owns
            // for the duration of this message, and its lpCreateParams is the
            // state box `run` passed to CreateWindowExW, which outlives the
            // window: storing it is what St's invariant rests on.
            unsafe {
                let cs = &*(lparam.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
            refresh_theme(hwnd);
            create_controls(hwnd);

            // Accept `.torrent` files dragged from Explorer (FR-1).
            // SAFETY: a call on this window's own handle.
            unsafe { DragAcceptFiles(hwnd, true) };
            let tray = add_tray_icon(hwnd, "Underpass");
            if let Some(st) = state_of(hwnd) {
                // SAFETY: `st` is live on the UI thread (St's invariant); a
                // plain field store.
                unsafe { (*st.0).tray = tray };
                apply_font(hwnd, st);
            }
            create_menu(hwnd);
            theme_menu_bar(hwnd);
            layout(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            if let Some(st) = state_of(hwnd) {
                if super::find::command(hwnd, st, id, wparam.0 >> 16) { return LRESULT(0); }
                handle_command(hwnd, st, id);
                // Clicking a button gives it the keyboard focus, which would
                // leave the arrow keys, Space and Delete going to the button
                // instead of the list (FR-38). The window takes it back.
                // SAFETY: `st` is live on the UI thread (St's invariant), and
                // the flag is copied before SetFocus, which re-enters the
                // window procedure; SetFocus takes this window's own handle.
                unsafe {
                    if !(*st.0).exiting {
                        let _ = SetFocus(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            // `paint` covers the whole client area from an off-screen bitmap,
            // so erasing first would only flash the background colour.
            LRESULT(1)
        }
        WM_MOUSEWHEEL => {
            // Three rows per notch, the Windows default for lists.
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
            if let Some(st) = state_of(hwnd) {
                let dpi = dpi_of(hwnd);
                let mut cursor = POINT {
                    x: lparam.0 as i16 as i32,
                    y: (lparam.0 >> 16) as i16 as i32,
                };
                // SAFETY: ScreenToClient writes only to this local point.
                let _ = unsafe { ScreenToClient(hwnd, &mut cursor) };
                let rows = -delta * 3 / 120;
                let (list_bottom, visible) = list_view(hwnd, dpi);
                if cursor.y >= list_bottom {
                    // SAFETY: `st` is live on the UI thread (St's invariant).
                    // The state lent to selected_file_tree is back when it
                    // returns (it calls only GetClientRect), and
                    // InvalidateRect just marks the window for a later
                    // WM_PAINT, so nothing re-enters while it is borrowed.
                    unsafe {
                        if let Some(view) = selected_file_tree(hwnd, &mut *st.0, dpi) {
                            if (view.left..view.right).contains(&cursor.x)
                                && (view.header_top..view.bottom()).contains(&cursor.y)
                            {
                                (*st.0).file_tree.scroll_wheel(delta, view.rows);
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                    }
                    return LRESULT(0);
                }
                // SAFETY: `st` is live on the UI thread (St's invariant); field
                // reads and writes, and InvalidateRect only queues a repaint.
                unsafe {
                    let total = (*st.0).view.indices.len();
                    let target = ((*st.0).scroll as i64 + rows as i64).max(0) as usize;
                    let next = clamp_scroll(target, total, visible);
                    if next != (*st.0).scroll {
                        (*st.0).scroll = next;
                        (*st.0).hover = None;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_OPEN_RETRY {
                // SAFETY: stops a timer of this window by id.
                let _ = unsafe { KillTimer(hwnd, TIMER_OPEN_RETRY) };
                if let Some(st) = state_of(hwnd) {
                    run_pending_open(hwnd, st);
                }
            } else if wparam.0 == TIMER_PLACEMENT {
                if let Some(st) = state_of(hwnd) {
                    super::placement::save(hwnd, st);
                }
            } else {
                if let Some(st) = state_of(hwnd) {
                    // SAFETY: `st` is live on the UI thread (St's invariant);
                    // the label handle and the flag are copied out.
                    let label = unsafe {
                        (*st.0)
                            .vpn_tooltip
                            .as_ref()
                            .filter(|_| (*st.0).model.status.vpn.is_some())
                            .map(|tooltip| tooltip.label)
                    };
                    // Asked with nothing borrowed: it can re-enter this window.
                    let over_label = label.is_some_and(|label| VpnTooltip::hovering(label, hwnd));
                    // SAFETY: as above; `update` only shows, moves and sets
                    // the text of the tooltip window, which is not this one.
                    unsafe {
                        let state = &mut *st.0;
                        if let Some(tooltip) = &mut state.vpn_tooltip {
                            tooltip.update(&state.model.status, over_label, Instant::now());
                        }
                    }
                    refresh_tray_tip(hwnd, st);
                }
                // Snapshots invalidate changed transfers. Between snapshots only
                // the sliding speed history needs to advance.
                if let Some(st) = state_of(hwnd) {
                    // SAFETY: pure state reads, a local RECT and an async invalidation.
                    unsafe {
                        let s = &*st.0;
                        if s.details_tab == super::DetailsTab::PieceGraph
                            && s.selected.first().is_some_and(|id| s.speed_history.has_samples(*id))
                        {
                            let mut rc = RECT::default();
                            let _ = GetClientRect(hwnd, &mut rc);
                            let dpi = dpi_of(hwnd);
                            let _ = InvalidateRect(hwnd, Some(&s.content(s.pane(rc, dpi), dpi)), false);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            let previous = dark_theme();
            refresh_theme(hwnd);
            if let Some(st) = state_of(hwnd) {
                // SAFETY: `st` is live on the UI thread (St's invariant);
                // clearing a String calls nothing.
                unsafe {
                    if let Some(tooltip) = &mut (*st.0).vpn_tooltip {
                        tooltip.text.clear();
                    }
                }
            }
            if previous != dark_theme() {
                // Native popups choose their theme when they are opened.
                // SAFETY: closes whatever menu this thread has open; it takes
                // no arguments.
                let _ = unsafe { EndMenu() };
                for list in List::ALL.into_iter().filter_map(|kind| kind.control(hwnd)) {
                    details_list::apply_theme(list);
                }
            }
            theme_menu_bar(hwnd);
            // SAFETY: request an asynchronous repaint of the new palette.
            let _ = unsafe { InvalidateRect(hwnd, None, false) };
            LRESULT(0)
        }
        WM_MEASUREITEM => {
            if let Some(st) = state_of(hwnd) {
                // SAFETY: `lparam` is WM_MEASUREITEM's LPARAM: a
                // MEASUREITEMSTRUCT the system owns for the duration of this
                // message.
                let item = unsafe { &mut *(lparam.0 as *mut windows::Win32::UI::Controls::MEASUREITEMSTRUCT) };
                if measure_menu_heading(hwnd, st, item) {
                    return LRESULT(1);
                }
            }
            default()
        }
        WM_DRAWITEM => {
            if let Some(st) = state_of(hwnd) {
                // SAFETY: `lparam` is WM_DRAWITEM's LPARAM: a DRAWITEMSTRUCT
                // the system owns for the duration of this message.
                let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
                if draw_menu_heading(st, item) || draw_toolbar_button(hwnd, st, item) {
                    return LRESULT(1);
                }
            }
            default()
        }
        WM_NOTIFY if lparam.0 != 0 => {
            // SAFETY: a non-null WM_NOTIFY LPARAM points to an NMHDR the
            // sender owns until this message returns; it is copied out.
            let header = unsafe { *(lparam.0 as *const NMHDR) };
            if header.idFrom == ID_DETAILS_TABS as usize && header.code == TCN_SELCHANGE {
                // SAFETY: TCM_GETCURSEL takes no pointers; `hwndFrom` is the
                // tab control that sent the notification.
                let index = unsafe { SendMessageW(header.hwndFrom, TCM_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
                if let (Some(st), Some(&(tab, _, _))) = (state_of(hwnd), DETAILS_TABS.get(index as usize)) {
                    select_details_tab(hwnd, st, tab);
                }
                return LRESULT(0);
            }
            if header.code == LVN_GETDISPINFOW {
                if let Some(st) = state_of(hwnd) {
                    // SAFETY: for LVN_GETDISPINFOW the NMHDR heads an
                    // NMLVDISPINFOW the list owns for this message, which the
                    // display functions fill in. `st` is live on the UI thread
                    // (St's invariant), and filling the item text calls
                    // nothing that can re-enter the window procedure.
                    unsafe {
                        let info = &mut *(lparam.0 as *mut NMLVDISPINFOW);
                        if header.idFrom == List::Peers as usize {
                            details_list::display_peer(&(*st.0).shown_peers.data, info);
                            return LRESULT(0);
                        }
                        if header.idFrom == List::Trackers as usize {
                            details_list::display_tracker(&(*st.0).shown_trackers.data, info);
                            return LRESULT(0);
                        }
                    }
                }
            }
            default()
        }
        WM_MENUCHAR => {
            let menu = HMENU(lparam.0 as *mut _);
            // SAFETY: reads this window's menu handle; no memory is passed.
            if menu == unsafe { GetMenu(hwnd) } {
                let key = char::from_u32((wparam.0 & 0xffff) as u32);
                if let Some(index) = MENU_HEADINGS.iter().position(|(c, _)| Some(*c) == key.map(|c| c.to_ascii_lowercase())) {
                    return LRESULT(((MNC_EXECUTE as usize) << 16 | index) as isize);
                }
            }
            default()
        }
        WM_INITMENUPOPUP => {
            let menu = HMENU(wparam.0 as *mut _);
            if let Some(st) = state_of(hwnd) {
                // SAFETY: menu handle lookups on this window; a missing menu
                // gives a null handle, which matches nothing.
                if menu == unsafe { GetSubMenu(GetMenu(hwnd), 1) } {
                    enable_torrent_items(menu, st);
                    return LRESULT(0);
                }
                // SAFETY: as above.
                if menu == unsafe { GetSubMenu(GetMenu(hwnd), 4) } {
                    super::update::sync_menu(menu, st);
                    return LRESULT(0);
                }
            }
            default()
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC => {
            let control = HWND(lparam.0 as *mut _);
            let dc = HDC(wparam.0 as *mut _);
            if let Some(st) = state_of(hwnd) {
                // SAFETY: looks up a child of this window by id.
                let is_vpn = unsafe { GetDlgItem(hwnd, ID_STATUS_VPN) }.ok() == Some(control);
                let text = if is_vpn {
                    // SAFETY: `st` is live on the UI thread (St's invariant),
                    // and the flag is read with no call in between.
                    let up = unsafe { (*st.0).model.status.vpn.as_ref().is_some_and(|v| v.connected) };
                    match (dark_theme(), up) {
                        (true, true) => rgb(111, 211, 142),
                        (true, false) => rgb(255, 137, 126),
                        (false, true) => VPN_UP,
                        (false, false) => VPN_DOWN,
                    }
                } else {
                    win_color(COLOR_WINDOWTEXT)
                };
                // SAFETY: WPARAM is the control's DC, lent by the system for
                // this message; colour calls on a stale DC fail.
                unsafe {
                    SetTextColor(dc, text);
                    SetBkColor(dc, win_color(COLOR_BTNFACE));
                    return LRESULT(theme_brush(dc, COLOR_BTNFACE).0 as isize);
                }
            }
            default()
        }
        WM_PAINT => {
            if let Some(st) = state_of(hwnd) {
                paint(hwnd, st);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            // Minimising hides the window, unless Settings keeps it on the
            // taskbar: the tray icon is the way back
            // (FR-48), and a hidden window is what "minimise to tray" means.
            // Without a tray icon the taskbar button is the way back, so the
            // window stays minimised rather than hidden.
            if wparam.0 as u32 == SIZE_MINIMIZED {
                // SAFETY: `st` is live on the UI thread (St's invariant); the
                // flags are copied out.
                if state_of(hwnd).is_some_and(|st| unsafe { (*st.0).tray && window_behaviour(st).minimise_to_tray }) {
                    // SAFETY: hides this window by its own handle.
                    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                }
                return LRESULT(0);
            }
            layout(hwnd);
            super::placement::changed(hwnd);
            LRESULT(0)
        }
        WM_MOVE => {
            super::placement::changed(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // The suggested rectangle keeps the window the same logical size on
            // the new display; the metrics and the font are re-derived from the
            // new DPI (FR-46).
            // SAFETY: WM_DPICHANGED's LPARAM points to a RECT the system owns
            // for the duration of this message; it is copied out.
            let suggested = unsafe { *(lparam.0 as *const RECT) };
            // SAFETY: moves this window by its own handle; no memory is passed.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    HWND(std::ptr::null_mut()),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            if let Some(st) = state_of(hwnd) {
                apply_font(hwnd, st);
            }
            layout(hwnd);
            // SAFETY: marks this window for a later WM_PAINT.
            let _ = unsafe { InvalidateRect(hwnd, None, false) };
            LRESULT(0)
        }
        WM_TRAY => {
            // The tray icon's clicks arrive here; `lParam` is the mouse
            // message (FR-48).
            if let Some(st) = state_of(hwnd) {
                tray_message(hwnd, st, lparam.0 as u32);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            // Track the row under the cursor so a click selects the right one
            // (FR-38).
            let y = (lparam.0 >> 16) as i16 as i32;
            if let Some(st) = state_of(hwnd) {
                let dpi = dpi_of(hwnd);
                // SAFETY: `st` is live on the UI thread (St's invariant). The
                // calls made while the state or the tree is borrowed
                // (GetClientRect in selected_file_tree, InvalidateRect) do not
                // re-enter the window procedure.
                unsafe {
                    if let Some(offset) = (*st.0).file_tree_drag_offset {
                        if let Some(view) = selected_file_tree(hwnd, &mut *st.0, dpi) {
                            let tree = &mut (*st.0).file_tree;
                            if let Some(scrollbar) = view.scrollbar(tree, dpi) {
                                tree.scroll = scrollbar.scroll_at(y - offset);
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                        return LRESULT(0);
                    }
                }
                let (_, visible) = list_view(hwnd, dpi);
                // SAFETY: `st` is live on the UI thread (St's invariant);
                // row_at only reads, and InvalidateRect only queues a repaint.
                unsafe {
                    let hover = row_at(&*st.0, y, super::find::top(st, dpi), scale(ROW_H, dpi), visible);
                    // Repaint only when the hovered row changes, so the marker
                    // follows the mouse without waiting for the next tick.
                    if hover != (*st.0).hover {
                        (*st.0).hover = hover;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
            // SAFETY: gives this window the focus by its own handle; no
            // reference into the state is held yet.
            let _ = unsafe { SetFocus(hwnd) };
            if let Some(st) = state_of(hwnd) {
                // The details pane has its own interactions and keeps the
                // torrent selection. Ctrl and Shift extend either selection.
                let dpi = dpi_of(hwnd);
                let ctrl = wparam.0 & MK_CONTROL.0 as usize != 0;
                let shift = wparam.0 & MK_SHIFT.0 as usize != 0;
                if y >= list_view(hwnd, dpi).0 {
                    // SAFETY: `st` is live on the UI thread (St's invariant).
                    // The borrows lent to selected_file_tree and to `click`
                    // end when they return, before SetCapture, which can
                    // re-enter the window procedure with WM_CAPTURECHANGED.
                    unsafe {
                        if let Some(view) = selected_file_tree(hwnd, &mut *st.0, dpi) {
                            let x = lparam.0 as i16 as i32;
                            if let Some(offset) = view.click(&mut (*st.0).file_tree, POINT { x, y }, dpi, ctrl, shift) {
                                (*st.0).file_tree_drag_offset = Some(offset);
                                let _ = SetCapture(hwnd);
                            }
                        }
                    }
                } else {
                    match row_under(hwnd, st, y) {
                        Some(target) => click_row(st, target, ctrl, shift),
                        // A plain click on empty space clears the selection.
                        None if !ctrl && !shift => {
                            // SAFETY: `st` is live on the UI thread (St's
                            // invariant); field writes only.
                            unsafe {
                                (*st.0).selected.clear();
                                (*st.0).anchor = None;
                            }
                        }
                        None => {}
                    }
                }
                // SAFETY: marks this window for a later WM_PAINT.
                let _ = unsafe { InvalidateRect(hwnd, None, false) };
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CANCELMODE | WM_CAPTURECHANGED => {
            if let Some(st) = state_of(hwnd) {
                // SAFETY: `st` is live on the UI thread (St's invariant). The
                // drag offset is taken out before ReleaseCapture, which
                // re-enters the window procedure with WM_CAPTURECHANGED.
                unsafe {
                    if (*st.0).file_tree_drag_offset.take().is_some() && msg != WM_CAPTURECHANGED {
                        let _ = ReleaseCapture();
                    }
                }
            }
            default()
        }
        WM_LBUTTONDBLCLK => {
            // Double-clicking a row opens its folder.
            let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
            if let Some(st) = state_of(hwnd) {
                // SAFETY: `st` is live on the UI thread (St's invariant), and
                // open_folder only copies from the row before handing the
                // work to a thread of its own.
                if let Some(row) = row_under(hwnd, st, y).and_then(|id| unsafe { (*st.0).model.row(id) }) {
                    open_folder(row);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            // A right-click on a row outside the selection selects just that
            // row, so the context menu acts on what was clicked.
            let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
            // SAFETY: gives this window the focus by its own handle; no
            // reference into the state is held yet.
            let _ = unsafe { SetFocus(hwnd) };
            if let Some(st) = state_of(hwnd) {
                if let Some(target) = row_under(hwnd, st, y) {
                    // SAFETY: `st` is live on the UI thread (St's invariant);
                    // the selection is read with no call in between.
                    if !unsafe { (*st.0).selected.contains(&target) } {
                        click_row(st, target, false, false);
                        // SAFETY: marks this window for a later WM_PAINT.
                        let _ = unsafe { InvalidateRect(hwnd, None, false) };
                    }
                }
            }
            LRESULT(0)
        }
        WM_CONTEXTMENU => {
            if List::ALL.iter().any(|kind| kind.control(hwnd) == Some(HWND(wparam.0 as *mut _))) {
                return LRESULT(0);
            }
            if let Some(st) = state_of(hwnd) {
                let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                if x == -1 && y == -1 {
                    // From the keyboard: open by the first selected row.
                    let dpi = dpi_of(hwnd);
                    // SAFETY: `st` is live on the UI thread (St's invariant);
                    // only an index and a scroll offset are read out.
                    let (index, scroll) = unsafe {
                        let index = (*st.0)
                            .selected
                            .first()
                            .and_then(|id| (*st.0).visible_rows().position(|r| r.id == *id));
                        (index, (*st.0).scroll)
                    };
                    let row_y = index.map_or(0, |i| i.saturating_sub(scroll) as i32);
                    let mut pt = POINT {
                        x: scale(EDGE_PAD * 4, dpi),
                        y: super::find::top(st, dpi) + (row_y + 1) * scale(ROW_H, dpi),
                    };
                    // SAFETY: ClientToScreen writes only to this local point.
                    let _ = unsafe { ClientToScreen(hwnd, &mut pt) };
                    show_context_menu(hwnd, st, pt, index.is_some());
                } else {
                    let screen = POINT { x, y };
                    let mut client = screen;
                    // SAFETY: ScreenToClient writes only to this local point.
                    let _ = unsafe { ScreenToClient(hwnd, &mut client) };
                    if show_file_priority_menu(hwnd, st, screen, client) {
                        return LRESULT(0);
                    }
                    if client.y >= list_view(hwnd, dpi_of(hwnd)).0 {
                        return LRESULT(0);
                    }
                    let on_row = row_under(hwnd, st, client.y).is_some();
                    show_context_menu(hwnd, st, screen, on_row);
                }
            }
            LRESULT(0)
        }
        WM_DROPFILES => {
            // Files dragged from Explorer (FR-1). The prompt opens from the
            // message loop, so Explorer is not kept waiting on the drop.
            if let Some(st) = state_of(hwnd) {
                // SAFETY: WM_DROPFILES's WPARAM is the HDROP the system hands
                // this window for the drop, not yet released.
                let files = unsafe { dropped_files(HDROP(wparam.0 as *mut _)) };
                // SAFETY: brings this window forward by its own handle.
                let _ = unsafe { SetForegroundWindow(hwnd) };
                queue_open(hwnd, st, files);
            }
            LRESULT(0)
        }
        WM_COPYDATA => {
            // A second launch handing over what it was asked to open. It also
            // means the user wants the window, so it comes forward.
            // SAFETY: `lparam` is WM_COPYDATA's LPARAM: a COPYDATASTRUCT the
            // system owns for the duration of this message.
            match (state_of(hwnd), unsafe { read_copydata(lparam) }) {
                (Some(st), Some(items)) => {
                    show_window(hwnd);
                    queue_open(hwnd, st, items);
                    LRESULT(1)
                }
                _ => LRESULT(0),
            }
        }
        WM_SNAPSHOT => {
            apply_snapshot(hwnd);
            LRESULT(0)
        }
        WM_SHOW_NOTICES => {
            if let Some(st) = state_of(hwnd) {
                show_notices(hwnd, st);
            }
            LRESULT(0)
        }
        WM_SHOW_UPDATE => {
            if let Some(st) = state_of(hwnd) {
                super::update::show(hwnd, st);
            }
            LRESULT(0)
        }
        WM_CHECK_DOWNLOAD_DIR => {
            if let Some(st) = state_of(hwnd) {
                warn_without_download_dir(hwnd, st);
            }
            LRESULT(0)
        }
        WM_OPEN_PENDING => {
            if let Some(st) = state_of(hwnd) {
                run_pending_open(hwnd, st);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if let Some(st) = state_of(hwnd) {
                handle_key(hwnd, st, wparam.0 as u32);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Closing hides the window in the tray, and Exit is explicit,
            // unless Settings makes closing exit (FR-48).
            // A window with no tray icon minimises instead, so it is not lost.
            // SAFETY: `st` is live on the UI thread (St's invariant); both
            // flags are copied out before any call below.
            let (exiting, tray) = state_of(hwnd)
                .map_or((false, false), |st| unsafe { ((*st.0).exiting, (*st.0).tray) });
            if let Some(st) = state_of(hwnd).filter(|st| !exiting && !window_behaviour(*st).close_to_tray) {
                // Exit tells the engine, then closes the window again.
                handle_command(hwnd, st, super::IDM_FILE_EXIT);
                return LRESULT(0);
            }
            // SAFETY: calls on this window's own handle, with no reference
            // into the state held across them.
            unsafe {
                if exiting {
                    // Destroying rather than quitting here lets
                    // WM_DESTROY take the tray icon down (FR-48).
                    let _ = DestroyWindow(hwnd);
                } else if tray {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            // SAFETY: stops this window's repaint timer by id, and posts the
            // quit message to this thread's queue; neither takes memory.
            unsafe {
                let _ = KillTimer(hwnd, TIMER_REPAINT);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            // A minimum size that keeps the list usable and the button row
            // (six buttons at a fixed pitch) from clipping its last button.
            // It is a logical size, so it scales with the display (FR-46).
            let dpi = dpi_of(hwnd);
            // SAFETY: `lparam` is WM_GETMINMAXINFO's LPARAM: a MINMAXINFO the
            // system owns for the duration of this message.
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize = POINT {
                x: scale(MIN_WIDTH, dpi),
                y: scale(MIN_HEIGHT, dpi),
            };
            LRESULT(0)
        }
        _ => default(),
    }
}

/// The row under a client-area point, for clicks: `None` in the header, below
/// the rows, or on the piece map. One function so the left click, the double
/// click and the right click agree.
pub(super) fn row_under(hwnd: HWND, st: St, y: i32) -> Option<i64> {
    let dpi = dpi_of(hwnd);
    let (_, visible) = list_view(hwnd, dpi);
    // SAFETY: `st` is live on the UI thread (St's invariant), and row_at only
    // reads the state.
    row_at(unsafe { &*st.0 }, y, super::find::top(st, dpi), scale(ROW_H, dpi), visible)
}

/// True while the given modifier key is held.
pub(super) fn key_down(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: GetKeyState takes a key code and reads this thread's key state.
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

/// Apply a click on a row to the selection: plain, Ctrl or Shift (FR-38).
pub(super) fn click_row(st: St, target: i64, ctrl: bool, shift: bool) {
    // SAFETY: `st` is live on the UI thread (St's invariant); field reads and
    // writes with no calls out.
    unsafe {
        let order: Vec<i64> = (*st.0).visible_rows().map(|r| r.id).collect();
        let (selected, anchor) =
            crate::input::click_selection(&(*st.0).selected, &order, (*st.0).anchor, target, ctrl, shift);
        (*st.0).selected = selected;
        (*st.0).anchor = anchor;
    }
}

/// Keyboard handling (FR-38): Space toggles pause, Delete removes, Enter opens
/// the folder, the arrows move, and the Ctrl shortcuts mirror the menus.
pub(super) fn handle_key(hwnd: HWND, st: St, key: u32) {
    let ctrl = key_down(VK_CONTROL);
    let shift = key_down(VK_SHIFT);
    match key {
        0x09 if ctrl => {
            // SAFETY: looks up this window's tab control by id, and sends it
            // TCM_GETCURSEL and TCM_SETCURSEL, which carry plain integers.
            let index = unsafe {
                let Ok(tabs) = GetDlgItem(hwnd, ID_DETAILS_TABS) else { return };
                let current = SendMessageW(tabs, TCM_GETCURSEL, WPARAM(0), LPARAM(0)).0.max(0) as usize;
                let step = if shift { DETAILS_TABS.len() - 1 } else { 1 };
                let index = (current + step) % DETAILS_TABS.len();
                SendMessageW(tabs, TCM_SETCURSEL, WPARAM(index), LPARAM(0));
                index
            };
            select_details_tab(hwnd, st, DETAILS_TABS[index].0);
        }
        0x09 => {
            // SAFETY: looks up and focuses this window's tab control by id.
            unsafe {
                if let Ok(tabs) = GetDlgItem(hwnd, ID_DETAILS_TABS) {
                    let _ = SetFocus(tabs);
                }
            }
        }
        0x4F if ctrl => handle_command(hwnd, st, IDM_FILE_ADD), // Ctrl+O
        0x55 if ctrl => handle_command(hwnd, st, IDM_FILE_ADD_MAGNET), // Ctrl+U
        0x56 if ctrl => handle_command(hwnd, st, IDM_FILE_PASTE), // Ctrl+V
        0x41 if ctrl => handle_command(hwnd, st, IDM_EDIT_SELECT_ALL), // Ctrl+A
        0x0D => handle_command(hwnd, st, IDM_EDIT_OPEN_FOLDER),  // Enter
        0x20 => {
            // Space toggles each selected torrent: running ones pause, the
            // rest start.
            // SAFETY: `st` is live on the UI thread (St's invariant); channel
            // sends cannot re-enter the window procedure.
            unsafe {
                for t in (*st.0).selected.clone() {
                    let Some(row) = (*st.0).model.row(t) else { continue };
                    let pause = row.state.is_active();
                    let cmd = if pause { Command::Pause(t) } else { Command::Start(t) };
                    let _ = (*st.0).tx.send(cmd);
                }
            }
        }
        0x2E => {
            // Delete removes, keeping the data; Shift+Delete deletes the data
            // too. Both ask first.
            let id = if shift { IDM_EDIT_REMOVE_DELETE } else { IDM_EDIT_REMOVE_KEEP };
            handle_command(hwnd, st, id);
        }
        // Up, Down, Page Up, Page Down, Home and End move the selection, and
        // the list scrolls to keep it in view.
        0x21..=0x24 | 0x26 | 0x28 => {
            // SAFETY: `st` is live on the UI thread (St's invariant); field
            // reads and writes, with only GetClientRect (in list_view) and
            // InvalidateRect called, neither of which re-enters.
            unsafe {
                let total = (*st.0).view.indices.len();
                if total == 0 {
                    return;
                }
                let first = (*st.0).selected.first().copied();
                let dpi = dpi_of(hwnd);
                let (_, visible) = list_view(hwnd, dpi);
                let current = (*st.0).visible_rows()
                    .position(|r| Some(r.id) == first);
                let next = next_selection(current, key, total, visible);
                let id = (*st.0).visible_rows().nth(next).unwrap().id;
                (*st.0).selected = vec![id];
                (*st.0).anchor = Some(id);
                (*st.0).scroll = clamp_scroll(scroll_to_show((*st.0).scroll, next, visible), total, visible);
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        _ => {}
    }
}

/// Read a WM_COPYDATA from a second launch: the items it was asked to open,
/// one per line. `None` when the message is not ours.
///
/// # Safety
///
/// `lparam` must be the LPARAM of a WM_COPYDATA message being handled: a
/// pointer to a COPYDATASTRUCT whose `lpData` holds `cbData` readable bytes.
pub(super) unsafe fn read_copydata(lparam: LPARAM) -> Option<Vec<String>> {
    // SAFETY: by this fn's contract `lparam` points to a live COPYDATASTRUCT.
    let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
    if data.dwData != COPYDATA_OPEN {
        return None;
    }
    let units = data.cbData as usize / 2;
    if units == 0 || data.lpData.is_null() {
        return Some(Vec::new());
    }
    // SAFETY: `lpData` is non-null and holds `cbData` bytes (the contract),
    // so `units` whole UTF-16 units; the system's copy of the data is
    // allocated with at least 2-byte alignment.
    let slice = unsafe { std::slice::from_raw_parts(data.lpData as *const u16, units) };
    Some(
        String::from_utf16_lossy(slice)
            .split('\n')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// The files dropped on the window (FR-1). Releases the drop.
///
/// # Safety
///
/// `drop` must be the HDROP of a WM_DROPFILES message being handled, not yet
/// released: the shell reads it as memory, and this function frees it with
/// DragFinish.
pub(super) unsafe fn dropped_files(drop: HDROP) -> Vec<String> {
    // SAFETY: `drop` is a live drop handle (the contract). Each query that
    // fills a buffer gets one of `len + 1` units, room for the `len`
    // characters the previous query reported and the NUL; the handle is
    // released once, after the last query.
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
            out.push(String::from_utf16_lossy(&buf[..got.min(len)]));
        }
        DragFinish(drop);
        out
    }
}
