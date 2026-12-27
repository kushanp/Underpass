//! Edit > Edit trackers: one torrent's tracker list, a URL on each line and
//! a blank line between tiers (FR-72).
//!
//! Built like `limits_dialog.rs`.

use crate::dialog::wide;
use crate::dialog_button;
use crate::icons;
use crate::settings_dialog::{message_fonts, place_sized};
use crate::theme::{self, theme_brush};
use underpass_core::{trackers, TrackerList};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SCROLLCARET, EM_SETLIMITTEXT, EM_SETSEL},
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{GetFocus, GetKeyState, SetFocus, VK_A, VK_CONTROL, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB},
            WindowsAndMessaging::*,
        },
    },
};

const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;

/// Layout metrics in logical (96 DPI) pixels, as in the Settings dialog.
const CLIENT_WIDTH: i32 = 560;
const MARGIN: i32 = 20;
const NOTE_HEIGHT: i32 = 20;
const LIST_HEIGHT: i32 = 220;
const BUTTON_HEIGHT: i32 = 30;
const SAVE_WIDTH: i32 = 100;
const CANCEL_WIDTH: i32 = 88;
const GAP: i32 = 8;

const NOTE_ID: usize = 102;
const DIVIDER_ID: usize = 103;
const LIST_ID: usize = 110;

/// The most text the list takes, in UTF-16 units. The control's own limit is
/// 32 767, which a long pasted list can pass.
const TEXT_LIMIT: usize = 1 << 20;

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);

/// A line that cannot be used: where it is in the text, in UTF-16 units, and
/// what is wrong with it.
#[derive(Debug, PartialEq)]
struct BadLine {
    start: usize,
    end: usize,
    message: String,
}

/// Read the text back, or say which line is wrong. A URL the torrent has
/// already is let through: some list trackers of a kind this client does not
/// use, and those must not stand in the way of an edit.
fn parse_text(text: &str, current: &[(String, usize)]) -> Result<TrackerList, BadLine> {
    let mut start = 0;
    for line in text.split('\n') {
        let length = line.encode_utf16().count();
        let shown_length = line.trim_end_matches('\r').encode_utf16().count();
        let url = line.trim();
        if !url.is_empty() && !current.iter().any(|(known, _)| known == url) {
            if let Err(why) = trackers::check(url) {
                let shown: String = url.chars().take(200).collect();
                return Err(BadLine { start, end: start + shown_length, message: format!("{shown}\n\n{why}") });
            }
        }
        start += length + 1;
    }
    Ok(trackers::parse(text))
}

struct Page {
    /// The list as the dialog first showed it.
    current: TrackerList,
    result: Option<TrackerList>,
    font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

/// Show the dialog over `owner`. Returns the edited list, or `None` when it
/// was cancelled or nothing changed.
pub(crate) fn show(owner: HWND, current: &[(String, usize)]) -> Option<TrackerList> {
    // SAFETY: a query with no failure mode; zero means "unknown".
    let dpi = unsafe { GetDpiForWindow(owner).max(96) as i32 };
    // The fonts are created for this dialog and deleted below, once its
    // window is gone.
    let (font, section_font) = message_fonts(dpi);
    let page = Page { current: shown(current), result: None, font, dpi, client_height: 0 };
    let (page, created) = MODAL.run(owner, page, |hwnd| {
        let (dpi, client_height) = with_page(hwnd, |page| (page.dpi, page.client_height)).unwrap_or((96, 0));
        place_sized(hwnd, owner, dpi, CLIENT_WIDTH, client_height);
        Ok(Some(item(hwnd, LIST_ID)))
    });
    if let Err(e) = created {
        underpass_log::error!("the trackers dialog could not be created: {e}");
    }
    for font in [font, section_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    let Page { current, result, .. } = page;
    result.filter(|new| *new != current)
}

/// A torrent's list as reading the untouched text gives it back: each URL
/// once and the tiers numbered from 0.
fn shown(current: &[(String, usize)]) -> TrackerList {
    trackers::parse(&trackers::format(current))
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassTrackers",
    title: "Edit trackers",
    style: WINDOW_STYLE_BITS,
    ex_style: WS_EX_DLGMODALFRAME,
    background: COLOR_BTNFACE,
    proc,
    bounds: (0, 0, 0, 0),
    pretranslate: Some(list_key),
};

/// The keys the dialog takes from the list. A multi-line edit asks for every
/// key, so without this Tab and Esc would do nothing in it. Enter is left to
/// it for a new line; Ctrl+Enter is OK.
fn list_key(hwnd: HWND, msg: &MSG) -> bool {
    let list = item(hwnd, LIST_ID);
    // SAFETY: reads which control has the focus.
    if msg.message != WM_KEYDOWN || unsafe { GetFocus() } != list {
        return false;
    }
    // SAFETY: reads a key's state, taking the key by value.
    let down = |key: u16| unsafe { GetKeyState(i32::from(key)) } < 0;
    let control = down(VK_CONTROL.0);
    let key = msg.wParam.0 as u16;
    let command = if key == VK_ESCAPE.0 {
        IDCANCEL
    } else if key == VK_RETURN.0 && control {
        IDOK
    } else if key == VK_A.0 && control {
        // SAFETY: EM_SETSEL takes positions by value.
        unsafe { SendMessageW(list, EM_SETSEL, WPARAM(0), LPARAM(-1)) };
        return true;
    } else if key == VK_TAB.0 && !control {
        // SAFETY: acts on the dialog's own controls by handle.
        unsafe {
            if let Ok(next) = GetNextDlgTabItem(hwnd, list, down(VK_SHIFT.0)) {
                let _ = SetFocus(next);
            }
        }
        return true;
    } else {
        return false;
    };
    // SAFETY: WM_COMMAND to this dialog, with a control id and no pointer.
    unsafe { SendMessageW(hwnd, WM_COMMAND, WPARAM(command.0 as usize), LPARAM(0)) };
    true
}

/// Run `f` on the page of this dialog's window `hwnd`; `None` for another
/// window, or while the page is in use further up the stack.
fn with_page<R>(hwnd: HWND, f: impl FnOnce(&mut Page) -> R) -> Option<R> {
    let cell = crate::dialog::page_cell(hwnd, MODAL.class)?;
    // SAFETY: `page_cell` checked the window is of this dialog's class, and
    // only `MODAL.run` creates those, with a `RefCell<Page>` that outlives
    // the window.
    let cell = unsafe { cell.cast::<std::cell::RefCell<Page>>().as_ref() };
    crate::dialog::borrow_page(cell, f)
}

fn build(hwnd: HWND, instance: HINSTANCE, page: &mut Page) -> Option<()> {
    let dpi = page.dpi;
    let px = |v: i32| v * dpi / 96;
    let font = page.font;
    let child = |class: PCWSTR,
                 text: &str,
                 style: WINDOW_STYLE,
                 (x, y, width, height): (i32, i32, i32, i32),
                 id: usize| {
        let text = wide(text);
        // SAFETY: `class` is a NUL-terminated `w!` name and `text` a
        // NUL-terminated buffer that outlives the call; the control is a child
        // of this dialog's own window, and the font is the dialog's, alive
        // until the dialog is gone.
        unsafe {
            let control = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(text.as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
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
    let button = |text: &str, style: WINDOW_STYLE, bounds, id, icon| {
        let control = child(w!("BUTTON"), text, WS_TABSTOP | style, bounds, id)?;
        dialog_button::install(control, icon).ok()?;
        Some(control)
    };
    let width = CLIENT_WIDTH - 2 * MARGIN;
    let note = |text: &str, y: i32| {
        child(w!("STATIC"), text, WINDOW_STYLE(SS_NOPREFIX), (MARGIN, y, width, NOTE_HEIGHT), NOTE_ID)
    };
    let mut y = MARGIN;
    note("Enter one tracker URL per line, starting with http://, https:// or udp://.", y)?;
    y += NOTE_HEIGHT;
    note("Leave a blank line between tiers. Trackers in the first tier are contacted first.", y)?;
    y += NOTE_HEIGHT + GAP;
    let list = child(
        w!("EDIT"),
        "",
        WS_TABSTOP
            | WS_BORDER
            | WS_VSCROLL
            | WS_HSCROLL
            | WINDOW_STYLE((ES_MULTILINE | ES_WANTRETURN | ES_AUTOVSCROLL | ES_AUTOHSCROLL) as u32),
        (MARGIN, y, width, LIST_HEIGHT),
        LIST_ID,
    )?;
    let text = wide(&trackers::format(&page.current).replace('\n', "\r\n"));
    // SAFETY: EM_SETLIMITTEXT takes a number, not a pointer, and `text` is
    // NUL-terminated and outlives the call that copies it. The text goes in
    // after the limit is raised: the control cannot be created with more
    // than its own limit.
    unsafe {
        SendMessageW(list, EM_SETLIMITTEXT, WPARAM(TEXT_LIMIT.max(text.len())), LPARAM(0));
        SetWindowTextW(list, PCWSTR(text.as_ptr())).ok()?;
    }
    y += LIST_HEIGHT + 14;
    child(w!("STATIC"), "", WINDOW_STYLE(SS_OWNERDRAW), (MARGIN, y, width, 1), DIVIDER_ID)?;
    y += 14;
    let cancel_x = CLIENT_WIDTH - MARGIN - CANCEL_WIDTH;
    button(
        "OK",
        WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
        (cancel_x - GAP - SAVE_WIDTH, y, SAVE_WIDTH, BUTTON_HEIGHT),
        IDOK.0 as usize,
        Some(&icons::CHECK),
    )?;
    button(
        "Cancel",
        WINDOW_STYLE(0),
        (cancel_x, y, CANCEL_WIDTH, BUTTON_HEIGHT),
        IDCANCEL.0 as usize,
        Some(&icons::X),
    )?;
    page.client_height = px(y + BUTTON_HEIGHT + MARGIN);
    Some(())
}

fn item(hwnd: HWND, id: usize) -> HWND {
    // SAFETY: looks up a child of `hwnd`; a stale handle makes it fail, and
    // the failure becomes a null handle.
    unsafe { GetDlgItem(hwnd, id as i32) }.unwrap_or_default()
}

fn text_of(control: HWND) -> String {
    // SAFETY: the buffer holds the text's length plus one unit for the NUL,
    // and GetWindowTextW writes at most that many; a stale handle gives an
    // empty string.
    unsafe {
        let mut text = vec![0; GetWindowTextLengthW(control).max(0) as usize + 1];
        let n = GetWindowTextW(control, &mut text);
        String::from_utf16_lossy(&text[..n.max(0) as usize])
    }
}

fn accept(hwnd: HWND) {
    let list = item(hwnd, LIST_ID);
    let text = text_of(list);
    let Some(parsed) = with_page(hwnd, |page| parse_text(&text, &page.current)) else {
        return;
    };
    match parsed {
        Ok(trackers) => {
            with_page(hwnd, |page| page.result = Some(trackers));
            // SAFETY: destroys this dialog's own window; the page is no
            // longer borrowed, so the messages it sends can reach it.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        Err(bad) => {
            let body = wide(&bad.message);
            // SAFETY: `body` is NUL-terminated and outlives the modal message
            // box, the title is a `w!` literal, and the remaining calls act on
            // the dialog's own list with positions by value. No page borrow is
            // held while the message box runs its loop.
            unsafe {
                theme::message_box(hwnd, PCWSTR(body.as_ptr()), w!("Edit trackers"), MB_OK | MB_ICONWARNING);
                let _ = SetFocus(list);
                SendMessageW(list, EM_SETSEL, WPARAM(bad.start), LPARAM(bad.end as isize));
                SendMessageW(list, EM_SCROLLCARET, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// The dialog's window procedure.
///
/// # Safety
///
/// Called by Windows for windows of this dialog's class, with a message's
/// genuine parameters.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            // SAFETY: `l` is WM_CREATE's LPARAM, pointing to this window's
            // CREATESTRUCTW, as `adopt_page` requires.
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
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let background = if msg == WM_CTLCOLORSTATIC { COLOR_BTNFACE } else { COLOR_WINDOW };
            theme::control_colors(HDC(w.0 as *mut _), background, false)
        }
        WM_DRAWITEM => {
            // SAFETY: `l` is WM_DRAWITEM's LPARAM: a DRAWITEMSTRUCT the system
            // owns for the duration of this message, and its DC is valid as
            // long.
            unsafe {
                let item = &*(l.0 as *const DRAWITEMSTRUCT);
                if item.CtlID as usize == DIVIDER_ID {
                    FillRect(item.hDC, &item.rcItem, theme_brush(item.hDC, COLOR_BTNSHADOW));
                    return LRESULT(1);
                }
            }
            LRESULT(0)
        }
        DM_GETDEFID => LRESULT(((DC_HASDEFID << 16) | IDOK.0 as u32) as isize),
        WM_COMMAND => {
            if (w.0 >> 16) == BN_CLICKED as usize {
                match w.0 & 0xffff {
                    id if id == IDOK.0 as usize => accept(hwnd),
                    id if id == IDCANCEL.0 as usize => {
                        // SAFETY: destroys this dialog's own window.
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        // SAFETY: passes this message's own parameters on unchanged.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[(&str, usize)]) -> TrackerList {
        items.iter().map(|(url, tier)| (url.to_string(), *tier)).collect()
    }

    /// Drive the real controls without showing the window: `edit` runs on
    /// the dialog, which is then accepted.
    fn run(current: &[(String, usize)], edit: impl FnOnce(HWND)) -> Option<TrackerList> {
        let page = Page { current: shown(current), result: None, font: None, dpi: 96, client_height: 0 };
        let (page, _) = MODAL.run(HWND::default(), page, |hwnd| {
            edit(hwnd);
            accept(hwnd);
            Err(windows::core::Error::empty())
        });
        page.result
    }

    fn type_in(hwnd: HWND, text: &str) {
        let text = wide(text);
        // SAFETY: `text` is NUL-terminated and alive for the call.
        unsafe { SetWindowTextW(item(hwnd, LIST_ID), PCWSTR(text.as_ptr())) }.unwrap();
    }

    #[test]
    fn an_untouched_dialog_gives_back_the_same_list() {
        // The second tracker is one this client cannot use; it stays.
        let current = list(&[("http://a/x", 0), ("http://a/x", 1), ("wss://b/", 1)]);
        let new = run(&current, |hwnd| {
            assert_eq!(text_of(item(hwnd, LIST_ID)), "http://a/x\r\n\r\nwss://b/\r\n");
        });
        assert_eq!(new, Some(shown(&current)));
        assert_eq!(new, Some(list(&[("http://a/x", 0), ("wss://b/", 1)])));
    }

    #[test]
    fn trackers_can_be_added_and_all_removed() {
        let current = list(&[("http://a/x", 0)]);
        let new = run(&current, |hwnd| type_in(hwnd, "http://a/x\r\nudp://b:1/announce\r\n\r\nhttps://c/"));
        assert_eq!(new, Some(list(&[("http://a/x", 0), ("udp://b:1/announce", 0), ("https://c/", 1)])));
        assert_eq!(run(&current, |hwnd| type_in(hwnd, "")), Some(Vec::new()));
    }

    #[test]
    fn a_long_list_is_shown_and_read_whole() {
        let current: TrackerList = (0..2000).map(|n| (format!("udp://tracker{n}.example:6969/announce"), 0)).collect();
        assert_eq!(run(&current, |_| {}), Some(current));
    }

    #[test]
    fn a_bad_line_is_pointed_out() {
        let bad = parse_text("http://a/\r\nb.example\r\nhttp://c/", &[]).unwrap_err();
        assert_eq!((bad.start, bad.end), (11, 20));
        assert!(bad.message.starts_with("b.example\n\n"), "{}", bad.message);
        assert!(parse_text("wss://b/", &list(&[("wss://b/", 3)])).is_ok());
        assert!(parse_text("wss://b/", &[]).is_err());
    }
}
