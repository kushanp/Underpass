//! Settings > Window and startup: what closing and minimising the window do,
//! and whether Windows starts Underpass (FR-48).
//!
//! Built like `advanced_dialog.rs`: the Settings dialog keeps what it returns
//! and saves it with everything else.

use crate::dialog_button;
use crate::icons;
use crate::settings_dialog::{message_fonts, place_sized};
use crate::theme::{self, theme_brush};
use underpass_model::{StartWithWindows, WindowBehaviour};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{Controls::DRAWITEMSTRUCT, HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
};

const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const SS_ENDELLIPSIS: u32 = 0x4000;

/// Layout metrics in logical (96 DPI) pixels, as in the Settings dialog.
const CLIENT_WIDTH: i32 = 440;
const MARGIN: i32 = 20;
const LABEL_WIDTH: i32 = 140;
const FIELD_X: i32 = MARGIN + LABEL_WIDTH + 8;
const COMBO_WIDTH: i32 = CLIENT_WIDTH - MARGIN - FIELD_X;
const ROW: i32 = 34;
const CONTROL_HEIGHT: i32 = 26;
/// A drop-down list's height includes its open list.
const COMBO_DROP_HEIGHT: i32 = 160;
const BUTTON_HEIGHT: i32 = 30;
const SAVE_WIDTH: i32 = 100;
const CANCEL_WIDTH: i32 = 88;
const GAP: i32 = 8;

const LABEL_ID: usize = 101;
const NOTE_ID: usize = 102;
const DIVIDER_ID: usize = 103;
/// Inputs from here up take the field background.
const FIRST_INPUT_ID: usize = 110;
const CLOSE_ID: usize = 110;
const MINIMISE_ID: usize = 111;
const START_ID: usize = 112;

/// The first choice in each of the first two lists is the notification area.
const CLOSE: [&str; 2] = ["Hide in the notification area", "Exit Underpass"];
const MINIMISE: [&str; 2] = ["Hide in the notification area", "Keep on the taskbar"];
/// In the order of [`StartWithWindows::ALL`].
const START: [&str; 3] = ["No", "Yes, open the window", "Yes, in the notification area"];

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);

/// What the dialog edits.
type Choices = (WindowBehaviour, StartWithWindows);

struct Page {
    current: Choices,
    result: Option<Choices>,
    font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Show the dialog over `owner`. Returns the edited choices, or `None` when it
/// was cancelled.
pub(crate) fn show(owner: HWND, current: Choices) -> Option<Choices> {
    // SAFETY: a query with no failure mode; zero means "unknown".
    let dpi = unsafe { GetDpiForWindow(owner).max(96) as i32 };
    // The fonts are created for this dialog and deleted below, once its
    // window is gone.
    let (font, section_font) = message_fonts(dpi);
    let page = Page {
        current,
        result: None,
        font,
        dpi,
        client_height: 0,
    };
    let (page, created) = MODAL.run(owner, page, |hwnd| {
        let (dpi, client_height) = with_page(hwnd, |page| (page.dpi, page.client_height)).unwrap_or((96, 0));
        place_sized(hwnd, owner, dpi, CLIENT_WIDTH, client_height);
        // SAFETY: finds a control on the dialog's own new window; a failure
        // gives `None`.
        Ok(unsafe { GetDlgItem(hwnd, FIRST_INPUT_ID as i32) }.ok())
    });
    if let Err(e) = created {
        underpass_log::error!("the window and startup dialog could not be created: {e}");
    }
    for font in [font, section_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    page.result
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassBehaviour",
    title: "Window and startup",
    style: WINDOW_STYLE_BITS,
    ex_style: WS_EX_DLGMODALFRAME,
    background: COLOR_BTNFACE,
    proc,
    bounds: (0, 0, 0, 0),
    pretranslate: None,
};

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
    let combo = |items: &[&str], selected: usize, y: i32, id: usize| {
        let control = child(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            (FIELD_X, y, COMBO_WIDTH, COMBO_DROP_HEIGHT),
            id,
        )?;
        for item in items {
            let item = wide(item);
            // SAFETY: `item` is NUL-terminated and alive for the call, and
            // the combo box is not owner-drawn, so CB_ADDSTRING copies it.
            unsafe { SendMessageW(control, CB_ADDSTRING, WPARAM(0), LPARAM(item.as_ptr() as isize)) };
        }
        // SAFETY: CB_SETCURSEL takes an index, not a pointer.
        unsafe { SendMessageW(control, CB_SETCURSEL, WPARAM(selected), LPARAM(0)) };
        Some(control)
    };
    let button = |text: &str, style: WINDOW_STYLE, bounds, id, icon| {
        let control = child(w!("BUTTON"), text, WS_TABSTOP | style, bounds, id)?;
        dialog_button::install(control, icon).ok()?;
        Some(control)
    };
    let label_style = WINDOW_STYLE(SS_CENTERIMAGE | SS_NOPREFIX | SS_ENDELLIPSIS);
    let label = |text: &str, y: i32| {
        child(w!("STATIC"), text, label_style, (MARGIN, y, LABEL_WIDTH, CONTROL_HEIGHT), LABEL_ID)
    };
    let note = |text: &str, x: i32, y: i32| {
        child(w!("STATIC"), text, label_style, (x, y, CLIENT_WIDTH - MARGIN - x, CONTROL_HEIGHT), NOTE_ID)
    };
    let (window, start) = page.current;
    let mut y = MARGIN;
    label("Closing the window", y)?;
    combo(&CLOSE, usize::from(!window.close_to_tray), y, CLOSE_ID)?;
    y += ROW;
    label("Minimising it", y)?;
    combo(&MINIMISE, usize::from(!window.minimise_to_tray), y, MINIMISE_ID)?;
    y += ROW;
    label("Start with Windows", y)?;
    let selected = StartWithWindows::ALL.iter().position(|s| *s == start).unwrap_or(0);
    combo(&START, selected, y, START_ID)?;
    y += ROW;
    note("Hidden, it keeps running: click its icon to show it.", MARGIN, y)?;
    y += ROW + 4;
    child(
        w!("STATIC"),
        "",
        WINDOW_STYLE(SS_OWNERDRAW),
        (MARGIN, y, CLIENT_WIDTH - 2 * MARGIN, 1),
        DIVIDER_ID,
    )?;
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

fn selection(hwnd: HWND, id: usize) -> usize {
    // SAFETY: CB_GETCURSEL takes no pointer.
    let index = unsafe { SendMessageW(item(hwnd, id), CB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
    usize::try_from(index).unwrap_or(0)
}

fn accept(hwnd: HWND) {
    let window = WindowBehaviour {
        close_to_tray: selection(hwnd, CLOSE_ID) == 0,
        minimise_to_tray: selection(hwnd, MINIMISE_ID) == 0,
    };
    let start = StartWithWindows::ALL.get(selection(hwnd, START_ID)).copied().unwrap_or_default();
    with_page(hwnd, |page| page.result = Some((window, start)));
    // SAFETY: destroys this dialog's own window; the page is no longer
    // borrowed, so the messages it sends can reach it.
    let _ = unsafe { DestroyWindow(hwnd) };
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
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let control = HWND(l.0 as *mut _);
            // SAFETY: the LPARAM is the control's handle; a stale one gives
            // id 0.
            let id = unsafe { GetDlgCtrlID(control) } as usize;
            let background = if msg == WM_CTLCOLORSTATIC && id < FIRST_INPUT_ID {
                COLOR_BTNFACE
            } else {
                COLOR_WINDOW
            };
            theme::control_colors(HDC(w.0 as *mut _), background, id == NOTE_ID)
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
            let id = w.0 & 0xffff;
            if (w.0 >> 16) == BN_CLICKED as usize {
                match id {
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

    /// Drive the real controls without showing the window.
    fn run(current: Choices, picks: &[(usize, usize)]) -> Option<Choices> {
        let page = Page { current, result: None, font: None, dpi: 96, client_height: 0 };
        let (page, _) = MODAL.run(HWND::default(), page, |hwnd| {
            for &(id, index) in picks {
                // SAFETY: plain values sent to this thread's own dialog.
                unsafe { SendMessageW(item(hwnd, id), CB_SETCURSEL, WPARAM(index), LPARAM(0)) };
            }
            accept(hwnd);
            Err(windows::core::Error::empty())
        });
        page.result
    }

    #[test]
    fn an_untouched_dialog_gives_back_the_choices() {
        for start in StartWithWindows::ALL {
            for (close_to_tray, minimise_to_tray) in [(true, true), (true, false), (false, true)] {
                let current = (WindowBehaviour { close_to_tray, minimise_to_tray }, start);
                assert_eq!(run(current, &[]), Some(current));
            }
        }
    }

    #[test]
    fn each_choice_can_be_changed() {
        let new = run(Default::default(), &[(CLOSE_ID, 1), (MINIMISE_ID, 1), (START_ID, 2)]);
        let window = WindowBehaviour { close_to_tray: false, minimise_to_tray: false };
        assert_eq!(new, Some((window, StartWithWindows::Tray)));
    }
}
