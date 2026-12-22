//! Options > Plugin settings: turn plugins on or off and edit their settings.
//!
//! Like the prompts in `dialog.rs`, this is an ordinary popup built from
//! standard child controls rather than a dialog template. The layout is in
//! logical pixels, scaled by the owner's DPI, and every control uses the
//! system message font, so it matches the main window (FR-46).

use crate::dialog::{choose_file, choose_folder, DialogResult};
use crate::dialog_button;
use crate::icons::{self, Icon};
use crate::model::{Browse, Command, PluginPanel, PluginView};
use crate::theme::{self, theme_brush, win_color};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{BST_CHECKED, DRAWITEMSTRUCT, EM_SCROLLCARET, EM_SETSEL},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus},
            WindowsAndMessaging::*,
        },
    },
};

/// Static-control styles (SS_*), which live in a windows feature this crate
/// does not enable.
const SS_RIGHT: u32 = 0x2;
const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const SS_ENDELLIPSIS: u32 = 0x4000;

/// Layout metrics in logical (96 DPI) pixels.
const CLIENT_WIDTH: i32 = 664;
const MARGIN: i32 = 20;
const LIST_WIDTH: i32 = 190;
const DETAIL_X: i32 = MARGIN + LIST_WIDTH + 24;
const DETAIL_WIDTH: i32 = CLIENT_WIDTH - MARGIN - DETAIL_X;
const CONTENT_TOP: i32 = 44;
const FIELD_TOP: i32 = 128;
const FIELD_ROW: i32 = 60;
const CONTROL_HEIGHT: i32 = 26;
const BUTTON_HEIGHT: i32 = 30;
const SAVE_WIDTH: i32 = 126;
const CANCEL_WIDTH: i32 = 88;
const BROWSE_WIDTH: i32 = 100;
const GAP: i32 = 8;

const LIST_ID: usize = 100;
const STATUS_ID: usize = 101;
const NOTE_ID: usize = 102;
const PLUGINS_LABEL_ID: usize = 103;
const DIVIDER_ID: usize = 104;
const CAPTION_ID: usize = 105;
const FIRST_INPUT_ID: usize = 106;
const STATIC_ID: usize = usize::MAX;

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);
const WINDOW_EX_STYLE_BITS: WINDOW_EX_STYLE = WS_EX_DLGMODALFRAME;

/// Each plugin keeps its own controls so switching plugins preserves edits.
struct Row {
    check: HWND,
    note: HWND,
    fields: Vec<Field>,
}

/// One setting's controls: its caption, its text field, and the Browse
/// button for a file or folder setting.
struct Field {
    caption: HWND,
    edit: HWND,
    browse: Option<HWND>,
}

struct Page<'a> {
    panel: &'a PluginPanel,
    changes: Vec<Command>,
    rows: Vec<Row>,
    list: HWND,
    heading: HWND,
    status: HWND,
    selected: Option<usize>,
    font: Option<HFONT>,
    heading_font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// What a plugin will be once the dialog's choice is saved.
fn status_text(plugin: &PluginView, checked: bool) -> &'static str {
    match (plugin.enabled, checked) {
        (_, true) if plugin.switches_live => "On",
        (_, false) if plugin.switches_live => "Off",
        (true, true) => "On",
        (false, false) => "Off",
        (false, true) => "Turns on after restart",
        (true, false) => "Turns off after restart",
    }
}

pub(crate) fn show(owner: HWND, panel: &PluginPanel) -> Vec<Command> {
    let mut page = Page {
        panel,
        changes: Vec::new(),
        rows: Vec::new(),
        list: HWND::default(),
        heading: HWND::default(),
        status: HWND::default(),
        selected: None,
        font: None,
        heading_font: None,
        // SAFETY: a query with no failure mode; zero means "unknown".
        dpi: unsafe { GetDpiForWindow(owner).max(96) as i32 },
        client_height: 0,
    };
    // The fonts are created for this dialog and deleted below, once its
    // window is gone.
    (page.font, page.heading_font) = message_fonts(page.dpi);
    let (page, _) = MODAL.run(owner, page, |hwnd| {
        let (dpi, client_height) = with_page(hwnd, |page| (page.dpi, page.client_height)).unwrap_or((96, 0));
        let list = with_page(hwnd, |page| page.list).unwrap_or_default();
        place(hwnd, owner, dpi, client_height);
        // SAFETY: a lookup of a control on the dialog's own new window.
        Ok(if list.is_invalid() { unsafe { GetDlgItem(hwnd, IDCANCEL.0) }.ok() } else { Some(list) })
    });
    for font in [page.font, page.heading_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    page.changes
}

/// The system message font and a larger version for the selected plugin name.
/// The caller owns the fonts and deletes them once nothing uses them.
fn message_fonts(dpi: i32) -> (Option<HFONT>, Option<HFONT>) {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: `metrics` is a whole NONCLIENTMETRICSW with its cbSize set,
    // which is what SPI_GETNONCLIENTMETRICS writes into, and the pointer is
    // only used during the call.
    let read = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&mut metrics as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi as u32,
        )
    };
    if read.is_err() {
        return (None, None);
    }
    let mut spec = metrics.lfMessageFont;
    // SAFETY: CreateFontIndirectW only reads the LOGFONTW it is lent.
    let body = unsafe { CreateFontIndirectW(&spec) };
    spec.lfHeight = spec.lfHeight * 3 / 2;
    spec.lfWeight = FW_SEMIBOLD.0 as i32;
    // SAFETY: as above.
    let heading = unsafe { CreateFontIndirectW(&spec) };
    (
        (!body.is_invalid()).then_some(body),
        (!heading.is_invalid()).then_some(heading),
    )
}

/// Size the window to its content and centre it over the owner, kept inside
/// the owner's monitor.
fn place(hwnd: HWND, owner: HWND, dpi: i32, client_height: i32) {
    let mut frame = RECT {
        right: CLIENT_WIDTH * dpi / 96,
        bottom: client_height,
        ..Default::default()
    };
    let mut anchor = RECT::default();
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: each call writes only into a local RECT or MONITORINFO lent to
    // it for the call (MONITORINFO with its cbSize set), and handles are
    // passed by value, so a stale owner makes the queries fail.
    let found = unsafe {
        let _ = AdjustWindowRectExForDpi(
            &mut frame,
            WINDOW_STYLE_BITS,
            false,
            WINDOW_EX_STYLE_BITS,
            dpi as u32,
        );
        let _ = GetWindowRect(owner, &mut anchor);
        GetMonitorInfoW(
            MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        )
        .as_bool()
    };
    let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
    let mut x = (anchor.left + anchor.right - width) / 2;
    let mut y = (anchor.top + anchor.bottom - height) / 2;
    if found {
        let work = monitor.rcWork;
        x = x.min(work.right - width).max(work.left);
        y = y.min(work.bottom - height).max(work.top);
    }
    // SAFETY: moves the dialog's window; a stale handle makes it fail.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassPluginSettings",
    title: "Plugin settings",
    style: WINDOW_STYLE_BITS,
    ex_style: WINDOW_EX_STYLE_BITS,
    background: COLOR_BTNFACE,
    proc,
    bounds: (0, 0, 0, 0),
    pretranslate: None,
};

/// Run `f` on the page of this dialog's window `hwnd`; `None` for another
/// window, or while the page is in use further up the stack.
fn with_page<R>(hwnd: HWND, f: impl for<'p> FnOnce(&mut Page<'p>) -> R) -> Option<R> {
    let cell = crate::dialog::page_cell(hwnd, MODAL.class)?;
    // SAFETY: `page_cell` checked the window is of this dialog's class, and
    // only `MODAL.run` creates those, with a `RefCell<Page>` that outlives
    // the window. `f` works for any lifetime, so the `'static` named here is
    // never relied on.
    let cell = unsafe { cell.cast::<std::cell::RefCell<Page<'static>>>().as_ref() };
    crate::dialog::borrow_page(cell, f)
}

/// Build the plugin list, the overlapping detail pages, and the action row.
fn build(hwnd: HWND, instance: HINSTANCE, page: &mut Page) -> Option<()> {
    let dpi = page.dpi;
    let px = |v: i32| v * dpi / 96;
    let font = page.font;
    let child =
        |class: PCWSTR, text: &str, style: WINDOW_STYLE, (x, y, width, height), id: usize| {
            let text = wide(text);
            // SAFETY: `text` is NUL-terminated and outlives the call, which
            // copies it; the class is a static `w!` name, the parent is the
            // dialog's own window, and WM_SETFONT carries a handle.
            unsafe {
                let control = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    PCWSTR(text.as_ptr()),
                    WS_CHILD | style,
                    px(x),
                    px(y),
                    px(width),
                    px(height),
                    hwnd,
                    HMENU(id as *mut _),
                    instance,
                    None,
                )
                .ok()?;
                if let Some(font) = font {
                    SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
                }
                Some(control)
            }
        };
    let button = |text, style, bounds, id, icon: Option<&'static Icon>| {
        let control = child(w!("BUTTON"), text, WS_TABSTOP | style, bounds, id)?;
        dialog_button::install(control, icon).ok()?;
        Some(control)
    };
    let label_style = WINDOW_STYLE(SS_CENTERIMAGE | SS_NOPREFIX | SS_ENDELLIPSIS);
    let inner = CLIENT_WIDTH - 2 * MARGIN;
    let divider = |x, y, width| {
        child(
            w!("STATIC"),
            "",
            WS_VISIBLE | WINDOW_STYLE(SS_OWNERDRAW),
            (x, y, width, 1),
            DIVIDER_ID,
        )
    };
    let footer_y = if page.panel.plugins.is_empty() {
        child(
            w!("STATIC"),
            "No plugins are loaded.",
            WS_VISIBLE | label_style,
            (MARGIN, MARGIN, inner, 36),
            STATIC_ID,
        )?;
        76
    } else {
        let max_fields = page.panel.plugins.iter().map(|p| p.settings.len()).max()?;
        let content_bottom = (FIELD_TOP + max_fields as i32 * FIELD_ROW + 28).max(276);

        child(
            w!("STATIC"),
            "Plugins",
            WS_VISIBLE | WINDOW_STYLE(SS_OWNERDRAW),
            (MARGIN, MARGIN - 4, LIST_WIDTH, 22),
            PLUGINS_LABEL_ID,
        )?;
        page.list = child(
            w!("LISTBOX"),
            "",
            WS_VISIBLE
                | WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
            (
                MARGIN,
                CONTENT_TOP,
                LIST_WIDTH,
                content_bottom - CONTENT_TOP,
            ),
            LIST_ID,
        )?;
        // SAFETY: LB_SETITEMHEIGHT on the list just made takes a plain
        // height.
        unsafe {
            SendMessageW(
                page.list,
                LB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(px(25) as isize),
            )
        };

        page.heading = child(
            w!("STATIC"),
            "",
            WS_VISIBLE | label_style,
            (DETAIL_X, CONTENT_TOP - 4, DETAIL_WIDTH, 32),
            STATIC_ID,
        )?;
        if let Some(font) = page.heading_font {
            // SAFETY: WM_SETFONT carries a font handle, not a pointer.
            unsafe { SendMessageW(page.heading, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0)) };
        }
        const SWITCH_Y: i32 = 80;
        const STATUS_WIDTH: i32 = 206;
        page.status = child(
            w!("STATIC"),
            "",
            WS_VISIBLE | label_style | WINDOW_STYLE(SS_RIGHT),
            (
                CLIENT_WIDTH - MARGIN - STATUS_WIDTH,
                SWITCH_Y,
                STATUS_WIDTH,
                CONTROL_HEIGHT,
            ),
            STATUS_ID,
        )?;
        divider(DETAIL_X, 114, DETAIL_WIDTH)?;

        let mut id = FIRST_INPUT_ID;
        for plugin in &page.panel.plugins {
            let name = wide(&plugin.name);
            // SAFETY: `name` is NUL-terminated and alive for the call, and the
            // list box is not owner-drawn, so LB_ADDSTRING copies it.
            let added = unsafe {
                SendMessageW(
                    page.list,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(name.as_ptr() as isize),
                )
            };
            if added.0 < 0 {
                return None;
            }
            let check = button(
                "&Enable plugin",
                WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                (
                    DETAIL_X,
                    SWITCH_Y,
                    DETAIL_WIDTH - STATUS_WIDTH - GAP,
                    CONTROL_HEIGHT,
                ),
                id,
                None,
            )?;
            id += 1;
            // SAFETY: BM_SETCHECK on the checkbox just made takes a plain
            // state.
            unsafe {
                SendMessageW(
                    check,
                    BM_SETCHECK,
                    WPARAM(usize::from(plugin.requested)),
                    LPARAM(0),
                )
            };

            let mut fields = Vec::new();
            let mut y = FIELD_TOP;
            for setting in &plugin.settings {
                let caption = child(
                    w!("STATIC"),
                    &setting.label,
                    label_style,
                    (DETAIL_X, y, DETAIL_WIDTH, 20),
                    CAPTION_ID,
                )?;
                y += 22;
                let has_browse = setting.browse != Browse::None;
                let edit_width = DETAIL_WIDTH - if has_browse { BROWSE_WIDTH + GAP } else { 0 };
                let edit = child(
                    w!("EDIT"),
                    &setting.value,
                    WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    (DETAIL_X, y, edit_width, CONTROL_HEIGHT),
                    id,
                )?;
                id += 1;
                let browse = if has_browse {
                    let browse = button(
                        "Browse…",
                        WINDOW_STYLE(0),
                        (DETAIL_X + edit_width + GAP, y, BROWSE_WIDTH, CONTROL_HEIGHT),
                        id,
                        Some(&icons::FOLDER_OPEN),
                    )?;
                    id += 1;
                    Some(browse)
                } else {
                    None
                };
                fields.push(Field {
                    caption,
                    edit,
                    browse,
                });
                y += FIELD_ROW - 22;
            }
            let note = child(
                w!("STATIC"),
                if fields.is_empty() {
                    "This plugin has no configurable settings."
                } else {
                    "Settings take effect after restarting Underpass."
                },
                label_style,
                (DETAIL_X, y, DETAIL_WIDTH, 22),
                NOTE_ID,
            )?;
            let row = Row {
                check,
                note,
                fields,
            };
            set_fields_enabled(&row, plugin.requested);
            page.rows.push(row);
        }
        // SAFETY: LB_SETCURSEL takes an index, not a pointer.
        unsafe { SendMessageW(page.list, LB_SETCURSEL, WPARAM(0), LPARAM(0)) };
        select_plugin(page, 0);
        content_bottom + 16
    };

    divider(MARGIN, footer_y, inner)?;
    let y = footer_y + 14;
    let cancel_x = CLIENT_WIDTH - MARGIN - CANCEL_WIDTH;
    let empty = page.rows.is_empty();
    if !empty {
        button(
            "Save changes",
            WS_VISIBLE | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            (cancel_x - GAP - SAVE_WIDTH, y, SAVE_WIDTH, BUTTON_HEIGHT),
            IDOK.0 as usize,
            Some(&icons::CHECK),
        )?;
    }
    let cancel_style = if empty {
        WINDOW_STYLE(BS_DEFPUSHBUTTON as u32)
    } else {
        WINDOW_STYLE(0)
    };
    button(
        if empty { "Close" } else { "Cancel" },
        WS_VISIBLE | cancel_style,
        (cancel_x, y, CANCEL_WIDTH, BUTTON_HEIGHT),
        IDCANCEL.0 as usize,
        Some(&icons::X),
    )?;
    page.client_height = px(y + BUTTON_HEIGHT + MARGIN);
    Some(())
}

impl Row {
    fn show(&self, command: SHOW_WINDOW_CMD) {
        // SAFETY: shows or hides the row's controls by handle; a stale one
        // makes the call fail.
        unsafe {
            let _ = ShowWindow(self.check, command);
            let _ = ShowWindow(self.note, command);
            for field in &self.fields {
                let _ = ShowWindow(field.caption, command);
                let _ = ShowWindow(field.edit, command);
                if let Some(browse) = field.browse {
                    let _ = ShowWindow(browse, command);
                }
            }
        }
    }
}

fn select_plugin(page: &mut Page, index: usize) {
    if page.selected == Some(index) || index >= page.rows.len() {
        return;
    }
    if let Some(old) = page.selected.replace(index) {
        page.rows[old].show(SW_HIDE);
    }
    let plugin = &page.panel.plugins[index];
    let row = &page.rows[index];
    let name = wide(&plugin.name);
    // SAFETY: `name` is NUL-terminated and alive for the call.
    let _ = unsafe { SetWindowTextW(page.heading, PCWSTR(name.as_ptr())) };
    update_status(page.status, plugin, is_checked(row.check));
    row.show(SW_SHOWNA);
}

fn is_checked(check: HWND) -> bool {
    // SAFETY: BM_GETCHECK takes no pointer.
    unsafe { SendMessageW(check, BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0 == BST_CHECKED.0 as isize
}

fn update_status(status: HWND, plugin: &PluginView, checked: bool) {
    let text = wide(status_text(plugin, checked));
    // SAFETY: `text` is NUL-terminated and alive for the call.
    let _ = unsafe { SetWindowTextW(status, PCWSTR(text.as_ptr())) };
}

/// A plugin's settings can be edited only while it is ticked.
fn set_fields_enabled(row: &Row, enabled: bool) {
    for field in &row.fields {
        // SAFETY: the caption is a plain STATIC whose user data nothing else
        // uses, so storing a flag there is ours to do; the rest take handles
        // and plain values.
        unsafe {
            SetWindowLongPtrW(field.caption, GWLP_USERDATA, isize::from(!enabled));
            let _ = InvalidateRect(field.caption, None, true);
            let _ = EnableWindow(field.edit, enabled);
            if let Some(browse) = field.browse {
                let _ = EnableWindow(browse, enabled);
            }
        }
    }
}

fn text_of(control: HWND) -> String {
    // SAFETY: GetWindowTextW is handed the buffer as a slice, so it writes
    // only within it; a stale handle makes the calls fail.
    unsafe {
        let mut text = vec![0; GetWindowTextLengthW(control).max(0) as usize + 1];
        let n = GetWindowTextW(control, &mut text);
        String::from_utf16_lossy(&text[..n.max(0) as usize])
    }
}

/// Open the file or folder picker for one setting, starting from what its
/// field holds, and put the choice back in the field.
fn pick_into(owner: HWND, edit: HWND, browse: Browse, label: &str) {
    let current = text_of(edit);
    let result = match browse {
        Browse::None => return,
        Browse::File {
            description,
            pattern,
        } => choose_file(owner, label, description, pattern, &current),
        Browse::Folder => choose_folder(owner, label, &current),
    };
    match result {
        DialogResult::Chosen(path) => {
            let text = wide(&path.display().to_string());
            // Put the caret at the end, so a long path shows its file name.
            let end = text.len() - 1;
            // SAFETY: `text` is NUL-terminated and alive for SetWindowTextW;
            // EM_SETSEL and EM_SCROLLCARET take plain offsets.
            unsafe {
                let _ = SetWindowTextW(edit, PCWSTR(text.as_ptr()));
                let _ = SetFocus(edit);
                SendMessageW(edit, EM_SETSEL, WPARAM(end), LPARAM(end as isize));
                SendMessageW(edit, EM_SCROLLCARET, WPARAM(0), LPARAM(0));
            }
        }
        DialogResult::Failed(reason) => underpass_log::error!("the {label} picker failed: {reason}"),
        _ => {}
    }
}

/// Turn what the user changed into commands for the engine.
fn collect(page: &mut Page) {
    for (plugin, row) in page.panel.plugins.iter().zip(&page.rows) {
        let enabled = is_checked(row.check);
        if enabled != plugin.requested {
            page.changes.push(Command::SetPluginEnabled {
                plugin: plugin.id.clone(),
                enabled,
            });
        }
        for (setting, field) in plugin.settings.iter().zip(&row.fields) {
            let value = text_of(field.edit);
            if value != setting.value {
                page.changes.push(Command::SetPluginSetting {
                    plugin: plugin.id.clone(),
                    key: setting.key.clone(),
                    value,
                });
            }
        }
    }
}

fn draw_static(hwnd: HWND, item: &DRAWITEMSTRUCT) -> bool {
    let dc = item.hDC;
    if item.CtlID as usize == DIVIDER_ID {
        // SAFETY: fills the item's rectangle on the DC the system lent for
        // this WM_DRAWITEM, with a shared brush.
        unsafe { FillRect(dc, &item.rcItem, theme_brush(dc, COLOR_BTNSHADOW)) };
        return true;
    }
    if item.CtlID as usize != PLUGINS_LABEL_ID {
        return false;
    }
    let rect = item.rcItem;
    // SAFETY: as above; the DPI query of the dialog fails harmlessly.
    let dpi = unsafe {
        FillRect(dc, &rect, theme_brush(dc, COLOR_BTNFACE));
        GetDpiForWindow(hwnd)
    }
    .max(96) as i32;
    let size = 16 * dpi / 96;
    let color = win_color(COLOR_WINDOWTEXT);
    icons::draw(
        dc,
        icons::PLUG,
        rect.left,
        (rect.top + rect.bottom - size) / 2,
        size,
        color,
    );

    // SAFETY: the DC's state is saved before the label's font and colours
    // are selected into it and restored after, so the system gets its DC back
    // as it lent it; the text calls are given buffers as slices.
    unsafe {
        let saved = SaveDC(dc);
        if saved != 0 {
            let font = SendMessageW(item.hwndItem, WM_GETFONT, WPARAM(0), LPARAM(0));
            if font.0 != 0 {
                SelectObject(dc, HGDIOBJ(font.0 as *mut _));
            }
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, color);
            let mut label = [0u16; 32];
            let length = GetWindowTextW(item.hwndItem, &mut label).max(0) as usize;
            let mut text_rect = RECT {
                left: rect.left + 22 * dpi / 96,
                ..rect
            };
            DrawTextW(
                dc,
                &mut label[..length],
                &mut text_rect,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            let _ = RestoreDC(dc, saved);
        }
    }
    true
}

/// The plugin settings dialog's window procedure.
///
/// # Safety
///
/// Called by Windows for a window of the dialog's class, with a message's
/// genuine parameters.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            // SAFETY: this is WM_CREATE, so `l` points to the window's
            // CREATESTRUCTW, as adopt_page requires.
            let instance = unsafe { crate::dialog::adopt_page(hwnd, l) };
            if with_page(hwnd, |page| build(hwnd, instance, page)).flatten().is_none() {
                return LRESULT(-1);
            }
            theme::theme_dialog(hwnd);
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            theme::theme_dialog(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => theme::erase_dialog(hwnd, HDC(w.0 as *mut _)),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let control = HWND(l.0 as *mut _);
            // SAFETY: `l` is the asking control's handle; it is only
            // queried, and a caption's user data is the flag
            // set_fields_enabled stores, read as a number.
            let (id, flagged, enabled) = unsafe {
                (
                    GetDlgCtrlID(control),
                    GetWindowLongPtrW(control, GWLP_USERDATA) != 0,
                    IsWindowEnabled(control).as_bool(),
                )
            };
            // Disabled edits use WM_CTLCOLORSTATIC instead of WM_CTLCOLOREDIT.
            let background = if msg == WM_CTLCOLORSTATIC && id < FIRST_INPUT_ID as i32 {
                COLOR_BTNFACE
            } else {
                COLOR_WINDOW
            };
            let id = id as usize;
            let muted = id == STATUS_ID
                || id == NOTE_ID
                || (id == CAPTION_ID && flagged)
                || !enabled;
            theme::control_colors(HDC(w.0 as *mut _), background, muted)
        }
        WM_DRAWITEM => {
            // SAFETY: `l` is WM_DRAWITEM's LPARAM: a DRAWITEMSTRUCT the
            // system owns for the duration of this message.
            let item = unsafe { &*(l.0 as *const DRAWITEMSTRUCT) };
            LRESULT(isize::from(draw_static(hwnd, item)))
        }
        DM_GETDEFID => {
            let empty = with_page(hwnd, |page| page.rows.is_empty()).unwrap_or(true);
            let id = if empty { IDCANCEL } else { IDOK };
            LRESULT(((DC_HASDEFID << 16) | id.0 as u32) as isize)
        }
        WM_COMMAND => {
            let id = w.0 & 0xffff;
            let notification = w.0 >> 16;
            let control = HWND(l.0 as *mut _);
            if id == LIST_ID && notification == LBN_SELCHANGE as usize {
                // SAFETY: LB_GETCURSEL on the notifying list takes no
                // pointer.
                let index = unsafe { SendMessageW(control, LB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
                with_page(hwnd, |page| select_plugin(page, index as usize));
            } else if notification == BN_CLICKED as usize {
                if id == IDOK.0 as usize {
                    with_page(hwnd, collect);
                    // SAFETY: closes the dialog's own window; the page is
                    // no longer borrowed.
                    let _ = unsafe { DestroyWindow(hwnd) };
                } else if id == IDCANCEL.0 as usize {
                    // SAFETY: as above.
                    let _ = unsafe { DestroyWindow(hwnd) };
                } else if id >= FIRST_INPUT_ID {
                    // The picker runs its own message loop, so its inputs
                    // are copied out and the page let go before it opens.
                    let target = with_page(hwnd, |page| {
                        let index = page.selected?;
                        let plugin = &page.panel.plugins[index];
                        let row = &page.rows[index];
                        if control == row.check {
                            let checked = is_checked(control);
                            update_status(page.status, plugin, checked);
                            set_fields_enabled(row, checked);
                            None
                        } else {
                            plugin
                                .settings
                                .iter()
                                .zip(&row.fields)
                                .find(|(_, field)| field.browse == Some(control))
                                .map(|(setting, field)| {
                                    (setting.browse, setting.label.clone(), field.edit)
                                })
                        }
                    });
                    if let Some((browse, label, edit)) = target.flatten() {
                        pick_into(hwnd, edit, browse, &label);
                    }
                }
            }
            LRESULT(0)
        }
        // SAFETY: hands the message on with the parameters Windows gave
        // it.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(enabled: bool, switches_live: bool) -> PluginView {
        PluginView {
            enabled,
            switches_live,
            ..Default::default()
        }
    }

    #[test]
    fn a_restart_plugin_says_when_its_change_lands() {
        assert_eq!(status_text(&plugin(true, false), true), "On");
        assert_eq!(status_text(&plugin(false, false), false), "Off");
        assert_eq!(
            status_text(&plugin(false, false), true),
            "Turns on after restart"
        );
        assert_eq!(
            status_text(&plugin(true, false), false),
            "Turns off after restart"
        );
    }

    #[test]
    fn a_live_plugin_follows_its_checkbox() {
        assert_eq!(status_text(&plugin(false, true), true), "On");
        assert_eq!(status_text(&plugin(true, true), false), "Off");
    }
}
