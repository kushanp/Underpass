//! Edit > Set limits: one torrent's speed limits and when it stops seeding
//! (FR-9, FR-10).
//!
//! Built like `advanced_dialog.rs`. The speed fields are in the units chosen
//! in Settings; each seeding limit follows the default, is off, or has a
//! value of its own.

use crate::dialog_button;
use crate::icons;
use crate::settings_dialog::{limit_caption, limit_text, message_fonts, parse_limit, place_sized};
use crate::theme::{self, theme_brush};
use underpass_core::{seeding, SeedDefaults, SeedLimit, SeedLimits};
use underpass_model::Units;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SETSEL},
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
};

const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const SS_ENDELLIPSIS: u32 = 0x4000;

/// Layout metrics in logical (96 DPI) pixels, as in the Settings dialog.
const CLIENT_WIDTH: i32 = 460;
const MARGIN: i32 = 20;
const LABEL_WIDTH: i32 = 130;
const FIELD_X: i32 = MARGIN + LABEL_WIDTH + 8;
const NUMBER_WIDTH: i32 = 90;
const COMBO_WIDTH: i32 = 140;
const VALUE_X: i32 = FIELD_X + COMBO_WIDTH + GAP;
const VALUE_WIDTH: i32 = 64;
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
const DOWNLOAD_ID: usize = 110;
const UPLOAD_ID: usize = 111;
const RATIO_KIND_ID: usize = 112;
const RATIO_ID: usize = 113;
const HOURS_KIND_ID: usize = 114;
const HOURS_ID: usize = 115;

/// The position of "Stop at" in a seeding limit's list, after the default
/// and "No limit".
const AT: usize = 2;

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);

/// What the dialog edits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Limits {
    pub(crate) download: Option<u64>,
    pub(crate) upload: Option<u64>,
    pub(crate) seeding: SeedLimits,
}

/// A ratio as a field shows it, empty for none.
pub(crate) fn ratio_text(ratio: Option<f64>) -> String {
    ratio.map(|r| ((r * 100.0).round() / 100.0).to_string()).unwrap_or_default()
}

/// A time as a field shows it, in hours, empty for none.
pub(crate) fn hours_text(seconds: Option<u64>) -> String {
    seconds.map(seeding::hours).unwrap_or_default()
}

/// A number above zero as typed, with either decimal mark.
fn positive(text: &str, max: f64) -> Option<f64> {
    text.replace(',', ".").parse::<f64>().ok().filter(|n| *n > 0.0 && *n <= max)
}

/// A ratio field back; empty is none. A field left as it was keeps the exact
/// `saved` value, here and in [`parse_hours`].
pub(crate) fn parse_ratio(text: &str, saved: Option<f64>) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text == ratio_text(saved) {
        return Ok(saved);
    }
    if text.is_empty() {
        return Ok(None);
    }
    positive(text, 10_000.0)
        .map(Some)
        .ok_or_else(|| "Enter a ratio above 0, such as 1.5, or leave it empty for no limit.".to_string())
}

/// An hours field back in seconds; empty is none.
pub(crate) fn parse_hours(text: &str, saved: Option<u64>) -> Result<Option<u64>, String> {
    let text = text.trim();
    if text == hours_text(saved) {
        return Ok(saved);
    }
    if text.is_empty() {
        return Ok(None);
    }
    positive(text, 100_000.0)
        .map(|h| Some(((h * 3600.0).round() as u64).max(1)))
        .ok_or_else(|| "Enter a number of hours above 0, such as 24 or 1.5, or leave it empty for no limit.".to_string())
}

/// What the fields hold, as typed.
struct Form {
    download: String,
    upload: String,
    /// The position chosen in each list, and the value beside it.
    ratio: (usize, String),
    hours: (usize, String),
}

/// A seeding limit's list position.
fn kind<T>(limit: SeedLimit<T>) -> usize {
    match limit {
        SeedLimit::Default => 0,
        SeedLimit::Off => 1,
        SeedLimit::At(_) => AT,
    }
}

/// A seeding limit's own value, if it has one.
fn own<T>(limit: SeedLimit<T>) -> Option<T> {
    match limit {
        SeedLimit::At(value) => Some(value),
        _ => None,
    }
}

fn chosen<T>(kind: usize, value: Result<Option<T>, String>, needs: &str) -> Result<SeedLimit<T>, String> {
    match kind {
        0 => Ok(SeedLimit::Default),
        AT => value?.map(SeedLimit::At).ok_or_else(|| needs.to_string()),
        _ => Ok(SeedLimit::Off),
    }
}

/// Check every field and build the limits, or say which field is wrong.
fn parse_form(form: &Form, current: &Limits, units: Units) -> Result<Limits, (usize, String)> {
    let SeedLimits { ratio, seconds } = current.seeding;
    Ok(Limits {
        download: parse_limit(&form.download, current.download, units).map_err(|e| (DOWNLOAD_ID, e))?,
        upload: parse_limit(&form.upload, current.upload, units).map_err(|e| (UPLOAD_ID, e))?,
        seeding: SeedLimits {
            ratio: chosen(form.ratio.0, parse_ratio(&form.ratio.1, own(ratio)), "Enter the ratio to stop at, such as 1.5.")
                .map_err(|e| (RATIO_ID, e))?,
            seconds: chosen(form.hours.0, parse_hours(&form.hours.1, own(seconds)), "Enter the hours to seed for, such as 24.")
                .map_err(|e| (HOURS_ID, e))?,
        },
    })
}

struct Page {
    current: Limits,
    defaults: SeedDefaults,
    /// The units the speed fields are in while the dialog is open.
    units: Units,
    result: Option<Limits>,
    font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Show the dialog over `owner`. Returns the edited limits, or `None` when it
/// was cancelled or nothing changed.
pub(crate) fn show(owner: HWND, current: Limits, defaults: SeedDefaults) -> Option<Limits> {
    // SAFETY: a query with no failure mode; zero means "unknown".
    let dpi = unsafe { GetDpiForWindow(owner).max(96) as i32 };
    // The fonts are created for this dialog and deleted below, once its
    // window is gone.
    let (font, section_font) = message_fonts(dpi);
    let page = Page {
        current,
        defaults,
        units: underpass_model::units::current(),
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
        underpass_log::error!("the limits dialog could not be created: {e}");
    }
    for font in [font, section_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    page.result.filter(|new| *new != current)
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassLimits",
    title: "Torrent limits",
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
    let combo = |default: &str, selected: usize, y: i32, id: usize| {
        let control = child(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            (FIELD_X, y, COMBO_WIDTH, COMBO_DROP_HEIGHT),
            id,
        )?;
        for item in [&format!("Default ({default})"), "No limit", "Stop at"] {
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
    let edit = |text: &str, x: i32, y: i32, width: i32, id: usize, number: bool| {
        let number = if number { ES_NUMBER as u32 } else { 0 };
        child(
            w!("EDIT"),
            text,
            WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | number),
            (x, y, width, CONTROL_HEIGHT),
            id,
        )
    };
    let (current, units, defaults) = (page.current, page.units, page.defaults);
    let or_none = |text: String| if text.is_empty() { "none".to_string() } else { text };
    let mut y = MARGIN;

    label(&limit_caption("Download", units), y)?;
    edit(&limit_text(current.download, units), FIELD_X, y, NUMBER_WIDTH, DOWNLOAD_ID, true)?;
    note("Blank or 0: unlimited", FIELD_X + NUMBER_WIDTH + GAP, y)?;
    y += ROW;
    label(&limit_caption("Upload", units), y)?;
    edit(&limit_text(current.upload, units), FIELD_X, y, NUMBER_WIDTH, UPLOAD_ID, true)?;
    y += ROW;
    let SeedLimits { ratio, seconds } = current.seeding;
    label("Seeding ratio", y)?;
    combo(&or_none(ratio_text(defaults.ratio)), kind(ratio), y, RATIO_KIND_ID)?;
    edit(&ratio_text(own(ratio)), VALUE_X, y, VALUE_WIDTH, RATIO_ID, false)?;
    y += ROW;
    label("Seeding time", y)?;
    let default_time = defaults.seconds.map(|s| format!("{} h", seeding::hours(s))).unwrap_or_default();
    combo(&or_none(default_time), kind(seconds), y, HOURS_KIND_ID)?;
    edit(&hours_text(own(seconds)), VALUE_X, y, VALUE_WIDTH, HOURS_ID, false)?;
    note("hours", VALUE_X + VALUE_WIDTH + GAP, y)?;
    y += ROW;
    note("The defaults are in Settings, under Limits.", FIELD_X, y)?;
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
    enable_values(hwnd);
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

fn selection(hwnd: HWND, id: usize) -> usize {
    // SAFETY: CB_GETCURSEL takes no pointer.
    let index = unsafe { SendMessageW(item(hwnd, id), CB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
    usize::try_from(index).unwrap_or(0)
}

/// Only a limit of the torrent's own has a value to type.
fn enable_values(hwnd: HWND) {
    for (list, field) in [(RATIO_KIND_ID, RATIO_ID), (HOURS_KIND_ID, HOURS_ID)] {
        // SAFETY: acts on the dialog's own field by handle.
        let _ = unsafe { EnableWindow(item(hwnd, field), selection(hwnd, list) == AT) };
    }
}

fn accept(hwnd: HWND) {
    let text = |id| text_of(item(hwnd, id));
    let form = Form {
        download: text(DOWNLOAD_ID),
        upload: text(UPLOAD_ID),
        ratio: (selection(hwnd, RATIO_KIND_ID), text(RATIO_ID)),
        hours: (selection(hwnd, HOURS_KIND_ID), text(HOURS_ID)),
    };
    let Some(parsed) = with_page(hwnd, |page| parse_form(&form, &page.current, page.units)) else {
        return;
    };
    match parsed {
        Ok(limits) => {
            with_page(hwnd, |page| page.result = Some(limits));
            // SAFETY: destroys this dialog's own window; the page is no
            // longer borrowed, so the messages it sends can reach it.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        Err((id, message)) => {
            let body = wide(&message);
            // SAFETY: `body` is NUL-terminated and outlives the modal message
            // box, the title is a `w!` literal, and the remaining calls act on
            // one of the dialog's own fields. No page borrow is held while the
            // message box runs its loop.
            unsafe {
                theme::message_box(hwnd, PCWSTR(body.as_ptr()), w!("Torrent limits"), MB_OK | MB_ICONWARNING);
                let field = item(hwnd, id);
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
            if (w.0 >> 16) == CBN_SELCHANGE as usize && (id == RATIO_KIND_ID || id == HOURS_KIND_ID) {
                enable_values(hwnd);
            }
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

    const CURRENT: Limits = Limits {
        download: Some(1500),
        upload: None,
        seeding: SeedLimits { ratio: SeedLimit::At(1.333), seconds: SeedLimit::Default },
    };

    /// Drive the real controls without showing the window: `edit` runs on
    /// the dialog, which is then accepted.
    fn run(current: Limits, edit: impl FnOnce(HWND)) -> Option<Limits> {
        let page = Page {
            current,
            defaults: SeedDefaults { ratio: None, seconds: Some(5400) },
            units: Units::default(),
            result: None,
            font: None,
            dpi: 96,
            client_height: 0,
        };
        let (page, _) = MODAL.run(HWND::default(), page, |hwnd| {
            edit(hwnd);
            accept(hwnd);
            Err(windows::core::Error::empty())
        });
        page.result
    }

    fn choose(hwnd: HWND, id: usize, index: usize) {
        let command = WPARAM(((CBN_SELCHANGE as usize) << 16) | id);
        // SAFETY: plain values sent to this thread's own dialog.
        unsafe {
            SendMessageW(item(hwnd, id), CB_SETCURSEL, WPARAM(index), LPARAM(0));
            SendMessageW(hwnd, WM_COMMAND, command, LPARAM(0));
        }
    }

    fn type_in(hwnd: HWND, id: usize, text: &str) {
        let text = wide(text);
        // SAFETY: `text` is NUL-terminated and alive for the call.
        unsafe { SetWindowTextW(item(hwnd, id), PCWSTR(text.as_ptr())) }.unwrap();
    }

    #[test]
    fn an_untouched_dialog_gives_back_the_exact_limits() {
        let shown = |hwnd| {
            assert_eq!(text_of(item(hwnd, DOWNLOAD_ID)), "1");
            assert_eq!(text_of(item(hwnd, RATIO_ID)), "1.33");
            assert_eq!(text_of(item(hwnd, HOURS_KIND_ID)), "Default (1.5 h)");
        };
        assert_eq!(run(CURRENT, shown), Some(CURRENT));
    }

    #[test]
    fn each_limit_can_be_changed_and_cleared() {
        let new = run(CURRENT, |hwnd| {
            type_in(hwnd, DOWNLOAD_ID, "");
            type_in(hwnd, UPLOAD_ID, "50");
            choose(hwnd, RATIO_KIND_ID, 1);
            choose(hwnd, HOURS_KIND_ID, AT);
            type_in(hwnd, HOURS_ID, "2,5");
        });
        let seeding = SeedLimits { ratio: SeedLimit::Off, seconds: SeedLimit::At(9000) };
        assert_eq!(new, Some(Limits { download: None, upload: Some(50 * 1024), seeding }));
    }

    #[test]
    fn a_limit_of_its_own_needs_a_value() {
        let form = |ratio: (usize, &str), hours: (usize, &str)| Form {
            download: "1".into(),
            upload: String::new(),
            ratio: (ratio.0, ratio.1.into()),
            hours: (hours.0, hours.1.into()),
        };
        let wrong = |ratio, hours| parse_form(&form(ratio, hours), &CURRENT, Units::default()).unwrap_err().0;
        assert_eq!(wrong((AT, ""), (0, "")), RATIO_ID);
        assert_eq!(wrong((AT, "0"), (0, "")), RATIO_ID);
        assert_eq!(wrong((AT, "inf"), (0, "")), RATIO_ID);
        assert_eq!(wrong((AT, "2"), (AT, "-1")), HOURS_ID);
        // What is left in a field that is not in use does not matter.
        assert!(parse_form(&form((0, "junk"), (1, "junk")), &CURRENT, Units::default()).is_ok());
    }
}
