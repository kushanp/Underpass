//! Settings > Advanced: buffer sizes, limits and intervals with a default
//! that suits most machines ([`underpass_core::tuning`]).
//!
//! Built like `picking_dialog.rs`: it edits a copy of the values, and the
//! Settings dialog keeps what it returns and saves it with everything else.
//! The rows come from the table, so a value added there appears here.

use crate::dialog_button;
use crate::icons;
use crate::settings_dialog::{message_fonts, place_sized};
use crate::theme::{self, theme_brush};
use underpass_core::tuning::{Group, Tunable, ALL};
use underpass_core::Tuning;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SETSEL},
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::*,
        },
    },
};

const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const SS_ENDELLIPSIS: u32 = 0x4000;

/// Layout metrics in logical (96 DPI) pixels, as in the Settings dialog.
/// Each group of values is a column as wide as the Settings dialog.
const COLUMN_WIDTH: i32 = crate::settings_dialog::CLIENT_WIDTH;
const GROUPS: [(Group, &str); 2] = [(Group::Performance, "Performance"), (Group::Safety, "Safety")];
const CLIENT_WIDTH: i32 = COLUMN_WIDTH * GROUPS.len() as i32;
const MARGIN: i32 = 20;
const LABEL_WIDTH: i32 = 170;
const FIELD_X: i32 = MARGIN + LABEL_WIDTH + 12;
const FIELD_WIDTH: i32 = COLUMN_WIDTH - MARGIN - FIELD_X;
const NUMBER_WIDTH: i32 = 100;
const ROW: i32 = 34;
const CONTROL_HEIGHT: i32 = 26;
const BUTTON_HEIGHT: i32 = 30;
const SAVE_WIDTH: i32 = 100;
const CANCEL_WIDTH: i32 = 88;
const DEFAULTS_WIDTH: i32 = 140;
const GAP: i32 = 8;

const SECTION_ID: usize = 100;
const LABEL_ID: usize = 101;
const NOTE_ID: usize = 102;
const DIVIDER_ID: usize = 103;
const DEFAULTS_ID: usize = 104;
/// Inputs from here up take the field background: one per row of [`ALL`].
const FIRST_INPUT_ID: usize = 110;

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);

/// The values in a few words, for the Settings dialog's summary.
pub(crate) fn summary(tuning: &Tuning) -> String {
    match tuning.changed() {
        0 => "Defaults".to_string(),
        1 => "1 value changed".to_string(),
        n => format!("{n} values changed"),
    }
}

/// Check each field, as typed in shown units, against its bounds. The index
/// in an error is the row to fix.
fn parse_form(fields: &[String]) -> Result<Tuning, (usize, String)> {
    let mut tuning = Tuning::default();
    for (i, (t, text)) in ALL.iter().zip(fields).enumerate() {
        let (low, high) = (t.shown(t.min), t.shown(t.max));
        let shown = text
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| (low..=high).contains(n))
            .ok_or_else(|| (i, format!("Enter {} from {low} to {high} {}.", t.label.to_lowercase(), t.unit)))?;
        tuning.set(t, shown * t.scale);
    }
    Ok(tuning)
}

struct Page<'a> {
    current: &'a Tuning,
    result: Option<Tuning>,
    font: Option<HFONT>,
    section_font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Show the dialog over `owner`. Returns the edited values, or `None` when it
/// was cancelled.
pub(crate) fn show(owner: HWND, current: &Tuning) -> Option<Tuning> {
    let mut page = Page {
        current,
        result: None,
        font: None,
        section_font: None,
        // SAFETY: a query with no failure mode; zero means "unknown".
        dpi: unsafe { GetDpiForWindow(owner).max(96) as i32 },
        client_height: 0,
    };
    // The fonts are created for this dialog and deleted below, once its
    // window is gone.
    (page.font, page.section_font) = message_fonts(page.dpi);
    let (page, _) = MODAL.run(owner, page, |hwnd| {
        let (dpi, client_height) = with_page(hwnd, |page| (page.dpi, page.client_height)).unwrap_or((96, 0));
        place_sized(hwnd, owner, dpi, CLIENT_WIDTH, client_height);
        // SAFETY: finds a control on the dialog's own new window; a failure
        // gives `None`.
        Ok(unsafe { GetDlgItem(hwnd, FIRST_INPUT_ID as i32) }.ok())
    });
    for font in [page.font, page.section_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    page.result
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassAdvanced",
    title: "Advanced",
    style: WINDOW_STYLE_BITS,
    ex_style: WS_EX_DLGMODALFRAME,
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
    let label_style = WINDOW_STYLE(SS_CENTERIMAGE | SS_NOPREFIX | SS_ENDELLIPSIS);
    let note = |text: &str, x: i32, y: i32, width: i32| {
        child(w!("STATIC"), text, label_style, (x, y, width, CONTROL_HEIGHT), NOTE_ID)
    };
    let number_note_x = FIELD_X + NUMBER_WIDTH + GAP;
    let number_note_width = FIELD_WIDTH - NUMBER_WIDTH - GAP;
    let top = MARGIN - 4;
    note(
        "Each applies at once. Leave them be unless you know why.",
        MARGIN,
        top,
        CLIENT_WIDTH - 2 * MARGIN,
    )?;
    // One column per group, side by side; tab order runs down each.
    let mut bottom = top + ROW;
    for (column, (group, title)) in GROUPS.iter().enumerate() {
        let x = column as i32 * COLUMN_WIDTH;
        let mut y = top + ROW;
        let heading = child(
            w!("STATIC"),
            title,
            label_style,
            (x + MARGIN, y, COLUMN_WIDTH - 2 * MARGIN, CONTROL_HEIGHT),
            SECTION_ID,
        )?;
        if let Some(font) = page.section_font {
            // SAFETY: WM_SETFONT carries a font handle, not a pointer.
            unsafe { SendMessageW(heading, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0)) };
        }
        y += ROW;
        for (i, t) in ALL.iter().enumerate().filter(|(_, t)| t.group == *group) {
            child(
                w!("STATIC"),
                t.label,
                label_style,
                (x + MARGIN + 12, y, LABEL_WIDTH - 12, CONTROL_HEIGHT),
                LABEL_ID,
            )?;
            child(
                w!("EDIT"),
                &t.shown(page.current.get(t)).to_string(),
                WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_NUMBER as u32),
                (x + FIELD_X, y, NUMBER_WIDTH, CONTROL_HEIGHT),
                FIRST_INPUT_ID + i,
            )?;
            note(&unit_line(t), x + number_note_x, y, number_note_width)?;
            y += ROW - 6;
            note(t.note, x + MARGIN + 12, y, COLUMN_WIDTH - 2 * MARGIN - 12)?;
            y += ROW;
        }
        bottom = bottom.max(y);
    }
    let mut y = bottom;
    child(
        w!("STATIC"),
        "",
        WINDOW_STYLE(SS_OWNERDRAW),
        (MARGIN, y, CLIENT_WIDTH - 2 * MARGIN, 1),
        DIVIDER_ID,
    )?;
    y += 14;
    button(
        "Restore defaults",
        WINDOW_STYLE(0),
        (MARGIN, y, DEFAULTS_WIDTH, BUTTON_HEIGHT),
        DEFAULTS_ID,
        None,
    )?;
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

/// The unit and the default beside a field.
fn unit_line(t: &Tunable) -> String {
    format!("{}, default {}", t.unit, t.shown(t.default))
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

fn restore_defaults(hwnd: HWND) {
    for (i, t) in ALL.iter().enumerate() {
        let text = wide(&t.shown(t.default).to_string());
        // SAFETY: `text` is NUL-terminated and outlives the call, which sets
        // the text of one of the dialog's own fields.
        let _ = unsafe { SetWindowTextW(item(hwnd, FIRST_INPUT_ID + i), PCWSTR(text.as_ptr())) };
    }
}

fn accept(hwnd: HWND) {
    let fields: Vec<String> = (0..ALL.len()).map(|i| text_of(item(hwnd, FIRST_INPUT_ID + i))).collect();
    match parse_form(&fields) {
        Ok(tuning) => {
            with_page(hwnd, |page| page.result = Some(tuning));
            // SAFETY: destroys this dialog's own window; the page is no
            // longer borrowed, so the messages it sends can reach it.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        Err((row, message)) => {
            let body = wide(&message);
            // SAFETY: `body` is NUL-terminated and outlives the modal message
            // box, the title is a `w!` literal, and the remaining calls act on
            // one of the dialog's own fields. No page borrow is held while the
            // message box runs its loop.
            unsafe {
                theme::message_box(hwnd, PCWSTR(body.as_ptr()), w!("Advanced"), MB_OK | MB_ICONWARNING);
                let field = item(hwnd, FIRST_INPUT_ID + row);
                let _ = SetFocus(field);
                SendMessageW(field, EM_SETSEL, WPARAM(0), LPARAM(-1));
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
                    DEFAULTS_ID => restore_defaults(hwnd),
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
    use underpass_core::tuning::{HALF_OPEN, SEND_BUFFER};

    fn shown(tuning: &Tuning) -> Vec<String> {
        ALL.iter().map(|t| t.shown(tuning.get(t)).to_string()).collect()
    }

    #[test]
    fn an_untouched_form_gives_back_the_values() {
        let tuning = Tuning::default();
        assert_eq!(parse_form(&shown(&tuning)), Ok(tuning));
    }

    #[test]
    fn fields_are_in_shown_units_and_bounded() {
        let mut fields = shown(&Tuning::default());
        let send = ALL.iter().position(|t| t.key == SEND_BUFFER.key).unwrap();
        fields[send] = "512".into();
        assert_eq!(parse_form(&fields).unwrap().get(&SEND_BUFFER), 512 * 1024);
        let half_open = ALL.iter().position(|t| t.key == HALF_OPEN.key).unwrap();
        fields[half_open] = "0".into();
        assert_eq!(parse_form(&fields).unwrap_err().0, half_open);
        fields[half_open] = "lots".into();
        assert_eq!(parse_form(&fields).unwrap_err().0, half_open);
    }

    #[test]
    fn the_summary_counts_changes() {
        let mut tuning = Tuning::default();
        assert_eq!(summary(&tuning), "Defaults");
        tuning.set(&HALF_OPEN, 32);
        assert_eq!(summary(&tuning), "1 value changed");
    }
}
