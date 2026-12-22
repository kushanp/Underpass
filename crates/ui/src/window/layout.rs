//! Creating the window's controls and laying them out for its size and DPI (FR-46).

use crate::theme::{theme_brush, win_color};
use crate::details_list::{self, List};
use crate::model::StatusBar;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, HINSTANCE, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BACKGROUND_MODE, COLOR_BTNSHADOW, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontIndirectW, DeleteDC, DT_NOPREFIX,
    DrawTextW, FillRect, FrameRect,
    InvalidateRect, SelectObject, SetBkMode, SetTextColor,
};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, TCIF_TEXT, TCITEMW,
    TCM_INSERTITEMW, TCM_SETITEMSIZE, TCS_FIXEDWIDTH,
    WC_TABCONTROLW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetFocus,
    VK_CONTROL,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass,
    SetWindowSubclass,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_LEFT, SS_NOTIFY, SS_RIGHT};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{AppState, St, BUTTON_HEIGHT, BUTTON_PITCH, BUTTON_WIDTH, DETAILS_HEIGHT, DETAILS_TABS, DETAILS_TAB_HEIGHT, DETAILS_TAB_WIDTH, DetailsTab, EDGE_PAD, ID_DETAILS_TABS, ID_STATUS, ID_STATUS_SUPPORT, ID_STATUS_VPN, MIN_DETAILS_HEIGHT, STATUS_HEIGHT, STATUS_SUPPORT_WIDTH, STATUS_VPN_WIDTH, TOOLBAR_BUTTONS, TOOLBAR_GROUP_GAP, TOOLBAR_HEIGHT, dpi_of, scale, state_of, to_wide};
use super::proc::key_down;
use super::paint::paint_details_tabs;
use super::format::format_vpn_tooltip;

/// Create the action buttons and the status strip.
pub(super) fn create_controls(parent: HWND) {
    // SAFETY: GetModuleHandleW with no name only looks up this module's
    // handle; it reads no caller memory.
    let instance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(i) => i.into(),
        Err(_) => return,
    };
    // SAFETY: every class name and label is a NUL-terminated wide string that
    // outlives its call (the button labels are built with a trailing NUL and
    // dropped after it); the HMENU argument of a child window is its control
    // id, not a handle. A stale `parent` makes the calls fail.
    unsafe {
        for (id, label, _) in TOOLBAR_BUTTONS {
            let buf: Vec<u16> = format!("{label}\0").encode_utf16().collect();
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                PCWSTR(buf.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | BS_OWNERDRAW as u32),
                0,
                0,
                90,
                26,
                parent,
                HMENU(id as *mut _),
                instance,
                None,
            );
    }
    super::find::create(parent, instance);
    // The status strip is a static control showing the text we set each paint.
    let _ = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | SS_LEFT.0),
        0,
        0,
        10,
        20,
        parent,
        HMENU(ID_STATUS as *mut _),
        instance,
        None,
    );
    // The thread count, right-aligned and apart from the transfer figures.
    let _ = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | SS_RIGHT.0),
        0,
        0,
        10,
        20,
        parent,
        HMENU(ID_STATUS_SUPPORT as *mut _),
        instance,
        None,
    );
    }
    create_details_tabs(parent, instance);
    for kind in List::ALL {
        details_list::create(parent, instance, kind);
    }

    // The VPN indicator. SS_ENDELLIPSIS (0x4000) keeps a long address from
    // spilling into the thread count.
    // SAFETY: the class name and text are static `w!` literals, and the
    // HMENU argument is the control id.
    let vpn = unsafe { CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | SS_LEFT.0 | SS_NOTIFY.0 | 0x4000),
        0,
        0,
        0,
        20,
        parent,
        HMENU(ID_STATUS_VPN as *mut _),
        instance,
        None,
    ) };
    if let Ok(vpn) = vpn {
        if let Some(st) = state_of(parent) {
            let tooltip = create_vpn_tooltip(parent, vpn, instance);
            // SAFETY: `st` is live on the UI thread (St's invariant); the
            // tooltip was created above, so only the store happens here.
            unsafe { (*st.0).vpn_tooltip = tooltip };
        }
    }
}

pub(super) fn create_details_tabs(parent: HWND, instance: HINSTANCE) {
    // SAFETY: the structure is whole, with its size set, and read only during
    // the call.
    let _ = unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_WIN95_CLASSES,
        })
    };
    // SAFETY: WC_TABCONTROLW is a static class name, the window has no text,
    // and the HMENU argument is the control id.
    let Ok(tabs) = (unsafe { CreateWindowExW(
        WINDOW_EX_STYLE(0),
        WC_TABCONTROLW,
        None,
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | TCS_FIXEDWIDTH),
        0, 0, 0, 0,
        parent,
        HMENU(ID_DETAILS_TABS as *mut _),
        instance,
        None,
    ) }) else {
        return;
    };
    for (index, &(_, label, _)) in DETAILS_TABS.iter().enumerate() {
        let mut text = to_wide(label);
        let item = TCITEMW { mask: TCIF_TEXT, pszText: PWSTR(text.as_mut_ptr()), ..Default::default() };
        // SAFETY: TCM_INSERTITEMW reads `item` and the NUL-terminated `text`
        // it points to during the call, and both live until the loop's end;
        // the control copies the label.
        unsafe { SendMessageW(tabs, TCM_INSERTITEMW, WPARAM(index), LPARAM(&item as *const _ as isize)) };
    }
    // SAFETY: `details_tabs_proc` has the SUBCLASSPROC signature, and the
    // reference data is the parent's handle as a number, which the proc only
    // turns back into an HWND.
    let _ = unsafe { SetWindowSubclass(tabs, Some(details_tabs_proc), 1, parent.0 as usize) };
}

pub(super) fn select_details_tab(hwnd: HWND, st: St, tab: DetailsTab) {
    // SAFETY: `st` is live on the UI thread (St's invariant). These are
    // field reads and writes only; the block ends before ReleaseCapture,
    // which re-enters the window procedure with WM_CAPTURECHANGED.
    let dragging = unsafe {
        if (*st.0).details_tab == tab {
            return;
        }
        (*st.0).details_tab = tab;
        (*st.0).file_tree_drag_offset.take().is_some()
    };
    // SAFETY: calls on the window's own handles; a stale handle makes them
    // fail. No reference into the state is held across them.
    unsafe {
        if dragging {
            let _ = ReleaseCapture();
        }
        if let Ok(tabs) = GetDlgItem(hwnd, ID_DETAILS_TABS) {
            let _ = InvalidateRect(tabs, None, false);
        }
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// The common control provides tab navigation and accessibility while the
/// header uses the same palette as the toolbar and the details pane.
///
/// # Safety
///
/// Called by Windows (through `SetWindowSubclass` in
/// [`create_details_tabs`]) for the details tab control, with a message's
/// genuine parameters, and `parent` the reference data given there.
pub(super) unsafe extern "system" fn details_tabs_proc(
    tabs: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    parent: usize,
) -> LRESULT {
    let parent = HWND(parent as *mut _);
    match msg {
        WM_PAINT => {
            paint_details_tabs(tabs, parent);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETFOCUS | WM_KILLFOCUS => {
            // SAFETY: marks the control's own window for repainting; no
            // rectangle is passed.
            let _ = unsafe { InvalidateRect(tabs, None, false) };
        }
        WM_KEYDOWN if wparam.0 == 0x09 => {
            if key_down(VK_CONTROL) {
                // SAFETY: WM_KEYDOWN's parameters are a key code and flags,
                // not pointers, so passing them on to the parent is sound.
                return unsafe { SendMessageW(parent, msg, wparam, lparam) };
            }
            // SAFETY: a call on the parent's handle; a stale one makes it fail.
            let _ = unsafe { SetFocus(parent) };
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            // SAFETY: removes the subclass installed in create_details_tabs,
            // with the same proc and id Windows passed in.
            let _ = unsafe { RemoveWindowSubclass(tabs, Some(details_tabs_proc), subclass_id) };
        }
        _ => {}
    }
    // SAFETY: the message and its parameters are the genuine ones Windows
    // passed to this subclass proc (this fn's contract), handed on unchanged.
    unsafe { DefSubclassProc(tabs, msg, wparam, lparam) }
}

pub(super) struct VpnTooltip {
    pub(super) window: HWND,
    pub(super) label: HWND,
    pub(super) hovered_since: Option<Instant>,
    pub(super) text: String,
}

impl VpnTooltip {
    /// Whether the cursor is over the VPN `label` of the foreground window
    /// `parent`. It takes no state: `WindowFromPoint` can send `parent`
    /// `WM_NCHITTEST`, so the caller asks before it borrows the tooltip.
    pub(super) fn hovering(label: HWND, parent: HWND) -> bool {
        let mut cursor = POINT::default();
        let mut bounds = RECT::default();
        // SAFETY: GetCursorPos and GetWindowRect write only to the two locals
        // above; the rest are queries by handle, which fail on a stale one.
        unsafe {
            GetForegroundWindow() == parent
                && GetCursorPos(&mut cursor).is_ok()
                && GetWindowRect(label, &mut bounds).is_ok()
                && (bounds.left..bounds.right).contains(&cursor.x)
                && (bounds.top..bounds.bottom).contains(&cursor.y)
                && {
                    // Win32 can return the window behind a static label.
                    let hit = WindowFromPoint(cursor);
                    GetAncestor(hit, GA_ROOT) == parent
                }
        }
    }

    pub(super) fn update(&mut self, status: &StatusBar, over_label: bool, now: Instant) {
        // SAFETY: a query on the tooltip's handle; a stale one reads as hidden.
        let visible = unsafe { IsWindowVisible(self.window).as_bool() };
        if !over_label {
            self.hovered_since = None;
            if visible {
                // SAFETY: hides the tooltip by handle; a stale one makes it fail.
                let _ = unsafe { ShowWindow(self.window, SW_HIDE) };
            }
            return;
        }
        let since = *self.hovered_since.get_or_insert(now);
        if now.duration_since(since) < Duration::from_millis(500) {
            return;
        }
        let text = format_vpn_tooltip(status);
        if (!visible || text != self.text) && self.draw(&text) {
            self.text = text;
            if !visible {
                // SAFETY: shows the tooltip by handle without activating it;
                // a stale handle makes it fail.
                let _ = unsafe { ShowWindow(self.window, SW_SHOWNOACTIVATE) };
            }
        }
    }

    pub(super) fn draw(&self, text: &str) -> bool {
        use windows::Win32::Graphics::Gdi::{
            GetDC, GetMonitorInfoW, MonitorFromWindow, ReleaseDC, DT_CALCRECT, DT_WORDBREAK,
            MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };

        let mut anchor = RECT::default();
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the calls write only to `anchor` and to `monitor`, whose
        // cbSize is set to its own size, as GetMonitorInfoW requires.
        let placed = unsafe {
            GetWindowRect(self.label, &mut anchor).is_ok()
                && GetMonitorInfoW(
                    MonitorFromWindow(self.label, MONITOR_DEFAULTTONEAREST),
                    &mut monitor,
                )
                .as_bool()
        };
        if !placed {
            return false;
        }

        let dpi = dpi_of(self.label);
        let work = monitor.rcWork;
        let width = scale(360, dpi).min(work.right - work.left);
        let padding = scale(8, dpi);
        let gap = scale(4, dpi);
        let mut wide = to_wide(text);
        wide.pop();
        let flags = DT_NOPREFIX | DT_WORDBREAK;
        // SAFETY: the screen DC is released, and the memory DC and bitmap
        // deleted, on every path out of the block, after the original bitmap
        // is selected back in; the font is the label's own and is only
        // selected, never deleted. DrawTextW and UpdateLayeredWindow read
        // and write only locals that live through the calls.
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return false;
            }
            let dc = CreateCompatibleDC(screen);
            if dc.is_invalid() {
                ReleaseDC(None, screen);
                return false;
            }

            let font = SendMessageW(self.label, WM_GETFONT, WPARAM(0), LPARAM(0));
            if font.0 != 0 {
                SelectObject(dc, HGDIOBJ(font.0 as *mut _));
            }
            let mut content = RECT { right: width - 2 * padding, ..Default::default() };
            DrawTextW(dc, &mut wide, &mut content, flags | DT_CALCRECT);
            let height = (content.bottom + 2 * padding).min(work.bottom - work.top);
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let updated = if bitmap.is_invalid() {
                false
            } else {
                let old_bitmap = SelectObject(dc, HGDIOBJ(bitmap.0));
                let bounds = RECT { right: width, bottom: height, ..Default::default() };
                FillRect(dc, &bounds, theme_brush(dc, COLOR_WINDOW));
                FrameRect(dc, &bounds, theme_brush(dc, COLOR_BTNSHADOW));
                SetBkMode(dc, BACKGROUND_MODE(1));
                SetTextColor(dc, win_color(COLOR_WINDOWTEXT));
                let mut content = RECT {
                    left: padding,
                    top: padding,
                    right: width - padding,
                    bottom: height - padding,
                };
                DrawTextW(dc, &mut wide, &mut content, flags);

                // Publish a complete frame so live updates cannot expose a blank
                // background or replay the native tooltip's show animation.
                let above = anchor.top - gap - height;
                let y = if above >= work.top { above } else { anchor.bottom + gap };
                let origin = POINT {
                    x: (anchor.right - width).clamp(work.left, work.right - width),
                    y: y.clamp(work.top, work.bottom - height),
                };
                let result = UpdateLayeredWindow(
                    self.window, screen, Some(&origin), Some(&SIZE { cx: width, cy: height }),
                    dc, Some(&POINT::default()), COLORREF(0), None, ULW_OPAQUE,
                );
                SelectObject(dc, old_bitmap);
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                result.is_ok()
            };
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
            updated
        }
    }
}

pub(super) fn create_vpn_tooltip(parent: HWND, vpn: HWND, instance: HINSTANCE) -> Option<VpnTooltip> {
    // SAFETY: the class name is a static `w!` literal, and the window has no
    // text; a stale `parent` makes the call fail.
    let tooltip = unsafe { CreateWindowExW(
        WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
        w!("STATIC"),
        None,
        WS_POPUP,
        0,
        0,
        0,
        0,
        parent,
        None,
        instance,
        None,
    ) }
    .ok()?;
    Some(VpnTooltip {
        window: tooltip,
        label: vpn,
        hovered_since: None,
        text: String::new(),
    })
}

/// Position the controls for the current client size, scaling every metric by
/// the window's DPI (FR-46).
pub(super) fn layout(hwnd: HWND) {
    let mut rc = RECT::default();
    // SAFETY: GetClientRect writes only to this local rectangle.
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
        return;
    }
    let width = rc.right - rc.left;
    let height = rc.bottom - rc.top;
    let dpi = dpi_of(hwnd);
    let status_h = scale(STATUS_HEIGHT, dpi);
    let button_h = scale(BUTTON_HEIGHT, dpi);
    let button_w = scale(BUTTON_WIDTH, dpi);
    let pitch = scale(BUTTON_PITCH, dpi);
    let pad = scale(EDGE_PAD, dpi);
    let buttons_top = (scale(TOOLBAR_HEIGHT, dpi) - button_h) / 2;
    let Some(st) = state_of(hwnd) else { return };
    // SAFETY: copy geometry before messaging child windows.
    let pane = unsafe { (*st.0).pane(rc, dpi) };
    super::find::place(hwnd, st, pane, dpi);
    // SAFETY: calls on the window's own controls by handle, which fail on a
    // stale one; TCM_SETITEMSIZE carries the size in LPARAM, not a pointer.
    unsafe {
        for (i, (id, _, _)) in TOOLBAR_BUTTONS.iter().enumerate() {
            if let Ok(button) = GetDlgItem(hwnd, *id) {
                let group_gap = if i >= 2 { scale(TOOLBAR_GROUP_GAP, dpi) } else { 0 };
                let button_w = if *id == super::BTN_REMOVE { scale(150, dpi) } else { button_w };
                let left = pad + i as i32 * pitch + group_gap;
                let _ = MoveWindow(button, left, buttons_top, button_w, button_h, true);
            }
        }
        if let Ok(tabs) = GetDlgItem(hwnd, ID_DETAILS_TABS) {
            let header_h = scale(DETAILS_TAB_HEIGHT, dpi);
            let tab_w = scale(DETAILS_TAB_WIDTH, dpi);
            let tab_h = header_h - scale(5, dpi);
            let size = u32::from(tab_w as u16) | (u32::from(tab_h as u16) << 16);
            SendMessageW(tabs, TCM_SETITEMSIZE, WPARAM(0), LPARAM(size as isize));
            let _ = MoveWindow(tabs, pad, pane.top, tab_w * DETAILS_TABS.len() as i32 + scale(8, dpi), header_h, true);
        }
    }
    // SAFETY: pure geometry with no window calls.
    let content = unsafe { (*st.0).content(pane, dpi) };
    let bounds = RECT { left: content.left + pad, right: content.right - pad, ..content };
    for kind in List::ALL {
        if let Some(list) = kind.control(hwnd) {
            details_list::layout(list, bounds, dpi, kind);
        }
    }
    // The status strip spans the window's width, with the thread count at its
    // right end.
    let support_w = scale(STATUS_SUPPORT_WIDTH, dpi);
    let support_left = (width - pad - support_w).max(pad);
    // SAFETY: `st` is live on the UI thread (St's invariant), and the read
    // makes no call.
    let has_vpn = state_of(hwnd).is_some_and(|st| unsafe { (*st.0).model.status.vpn.is_some() });
    let vpn_w = if has_vpn { scale(STATUS_VPN_WIDTH, dpi) } else { 0 };
    let vpn_left = (support_left - vpn_w).max(pad);
    // SAFETY: moves the window's own status controls by handle; a stale
    // handle makes the calls fail.
    unsafe {
        if let Ok(status) = GetDlgItem(hwnd, ID_STATUS) {
            let _ = MoveWindow(
                status,
                pad,
                height - status_h,
                (vpn_left - pad).max(0),
                status_h,
                true,
            );
    }
    if let Ok(vpn) = GetDlgItem(hwnd, ID_STATUS_VPN) {
        let _ = MoveWindow(
            vpn,
            vpn_left,
            height - status_h,
            support_left - vpn_left,
            status_h,
            true,
        );
    }
    if let Ok(support) = GetDlgItem(hwnd, ID_STATUS_SUPPORT) {
        let _ = MoveWindow(support, support_left, height - status_h, support_w, status_h, true);
    }
    }
}

/// Give every control the message font for the window's DPI (FR-46).
///
/// Without this the controls keep the font they were created with, which is
/// sized for the display the process started on.
pub(super) fn apply_font(hwnd: HWND, st: St) {
    let dpi = dpi_of(hwnd) as u32;
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETNONCLIENTMETRICS writes a NONCLIENTMETRICSW, and the
    // pointer is to one whose size is passed and set in its cbSize.
    let got = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(&mut metrics as *mut _ as *mut core::ffi::c_void),
            0,
            dpi,
        )
    };
    if got.is_err() {
        return;
    }
    // SAFETY: reads the LOGFONTW in `metrics`, which SystemParametersInfo
    // has just filled in.
    let font = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };
    if font.is_invalid() {
        return;
    }
    // SAFETY: WM_SETFONT carries the font handle in WPARAM, not a pointer;
    // the font stays alive in the state until a later call replaces it.
    unsafe {
        for id in super::find::CONTROLS.into_iter().chain([ID_STATUS, ID_STATUS_SUPPORT, ID_STATUS_VPN, ID_DETAILS_TABS, List::Peers as i32, List::Trackers as i32]) {
            if let Ok(control) = GetDlgItem(hwnd, id) {
                let _ = SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            }
        }
    }
    // SAFETY: `st` is live on the UI thread (St's invariant), and the borrow
    // of the font slot ends with `replace`. The previous font is deleted
    // only after every control was switched to the new one above, and the
    // state no longer refers to it.
    unsafe {
        if let Some(previous) = (*st.0).font.replace(font) {
            let _ = DeleteObject(HGDIOBJ(previous.0));
        }
    }
}

/// Which torrent row is at client `y`, or `None` above the list or below the
/// last whole row shown. `visible` is how many rows fit, and the row index
/// counts from the scroll position.
pub(super) fn row_at(st: &AppState, y: i32, header_h: i32, row_h: i32, visible: usize) -> Option<i64> {
    if y < header_h {
        return None;
    }
    let on_screen = ((y - header_h) / row_h.max(1)) as usize;
    if on_screen >= visible {
        return None;
    }
    st.visible_rows().nth(st.scroll + on_screen).map(|r| r.id)
}

/// Column header height and row height in logical pixels (FR-46).
pub(super) const HEADER_H: i32 = 22;

pub(super) fn rows_top(dpi: i32) -> i32 {
    scale(TOOLBAR_HEIGHT, dpi) + scale(HEADER_H, dpi)
}
pub(super) const ROW_H: i32 = 20;
/// The height of the block progress bar in the piece map's detail row.
pub(super) const DETAIL_BAR_H: i32 = 8;

/// One list column: its header, its width in logical pixels, and how its
/// values are drawn (FR-37).
#[derive(Clone,Copy)]
pub(super) struct Column {
    pub(super) header: &'static str,
    /// The width in logical pixels. For the flexible column this is its
    /// minimum: it takes whatever width the fixed columns leave over.
    pub(super) width: i32,
    pub(super) right: bool,
    /// The one column that grows with the window (the name).
    pub(super) flex: bool,
    /// Drawn as a progress bar with the percentage on it (FR-44).
    pub(super) bar: bool,
}

pub(super) const fn col(header: &'static str, width: i32, right: bool) -> Column {
    Column { header, width, right, flex: false, bar: false }
}
pub(super) const fn flex_col(header: &'static str, width: i32) -> Column {
    Column { header, width, right: false, flex: true, bar: false }
}
pub(super) const fn bar_col(header: &'static str, width: i32) -> Column {
    Column { header, width, right: false, flex: false, bar: true }
}

/// The full list: name, state (with its reason), size, progress, the two
/// rates, the time left, and peer counts (FR-37).
pub(super) const COLUMNS: [Column; 9] = [
    flex_col("Name", 140),
    col("State", 130, false),
    col("Size", 70, true),
    bar_col("Progress", 90),
    col("Down", 70, true),
    col("Up", 70, true),
    col("ETA", 65, true),
    col("Peers", 50, true),
    col("Priority", 62, false),
];

/// Compact mode keeps name, state and progress (FR-45).
pub(super) const COMPACT_COLUMNS: [Column; 3] = [flex_col("Name", 300), col("State", 130, false), bar_col("Progress", 120)];

/// Each column's width in device pixels for a list `available` pixels wide.
///
/// The fixed columns are scaled for the DPI (FR-46); the flexible column takes
/// what is left, never less than its own minimum, so a wide window gives the
/// extra room to the name rather than to blank space on the right.
pub(super) fn column_widths(columns: &[Column], available: i32, dpi: i32) -> Vec<i32> {
    let fixed: i32 = columns
        .iter()
        .filter(|c| !c.flex)
        .map(|c| scale(c.width, dpi))
        .sum();
    columns
        .iter()
        .map(|c| {
            let min = scale(c.width, dpi);
            if c.flex {
                (available - fixed).max(min)
            } else {
                min
            }
        })
        .collect()
}

/// How many whole rows fit between the header and the bottom of the list.
pub(super) fn rows_that_fit(list_bottom: i32, header_h: i32, row_h: i32) -> usize {
    ((list_bottom - header_h) / row_h.max(1)).max(0) as usize
}

/// The furthest the list can scroll: the top row index that still fills the
/// view with rows.
pub(super) fn clamp_scroll(scroll: usize, total: usize, visible: usize) -> usize {
    scroll.min(total.saturating_sub(visible))
}

/// The scroll position that keeps row `index` in view, moving as little as
/// possible.
pub(super) fn scroll_to_show(scroll: usize, index: usize, visible: usize) -> usize {
    if visible == 0 || index < scroll {
        index
    } else if index >= scroll + visible {
        index + 1 - visible
    } else {
        scroll
    }
}

/// The row a navigation key moves the selection to. With nothing selected,
/// Down and Page Down start at the top and Up and Page Up at the bottom.
pub(super) fn next_selection(current: Option<usize>, key: u32, total: usize, visible: usize) -> usize {
    let last = total.saturating_sub(1);
    let page = visible.max(1);
    match (key, current) {
        (0x24, _) => 0,                                   // Home
        (0x23, _) => last,                                // End
        (0x28 | 0x22, None) => 0,                         // Down / Page Down
        (0x26 | 0x21, None) => last,                      // Up / Page Up
        (0x28, Some(i)) => (i + 1).min(last),
        (0x26, Some(i)) => i.saturating_sub(1),
        (0x22, Some(i)) => (i + page).min(last),
        (0x21, Some(i)) => i.saturating_sub(page),
        (_, Some(i)) => i.min(last),
        (_, None) => 0,
    }
}

/// The list's geometry for the window as it stands: where the list ends and
/// how many rows fit in it. Paint, hit-testing, the wheel and the keys all use
/// this, so they agree about what is on screen.
pub(super) fn list_view(hwnd: HWND, dpi: i32) -> (i32, usize) {
    let mut client = RECT::default();
    // SAFETY: GetClientRect writes only to this live local rectangle.
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    let Some(st) = state_of(hwnd) else { return (0,0) };
    // SAFETY: pure geometry under St's invariant.
    let bottom = unsafe { (*st.0).pane(client, dpi).top };
    (bottom, rows_that_fit(bottom, super::find::top(st, dpi), scale(ROW_H, dpi)))
}

/// Keep the graph readable at short window heights and leave room for torrent rows.
pub(super) fn details_bounds(client: RECT, dpi: i32) -> RECT {
    let bottom = (client.bottom - scale(STATUS_HEIGHT, dpi)).max(client.top);
    let available = (bottom - rows_top(dpi)).max(0);
    let preferred = (available / 2).clamp(scale(MIN_DETAILS_HEIGHT, dpi), scale(DETAILS_HEIGHT, dpi));
    let height = preferred.min((available - scale(2 * ROW_H, dpi)).max(0));
    RECT { top: bottom - height, bottom, ..client }
}

pub(super) fn details_content(pane: RECT, dpi: i32) -> RECT {
    let top = pane.top + scale(DETAILS_TAB_HEIGHT + EDGE_PAD, dpi);
    RECT { top: top.min(pane.bottom), ..pane }
}
