//! Help > About: the version, the licence and the project's page.

use crate::dialog_button;
use crate::settings_dialog::{message_fonts, place_sized};
use crate::theme::{self, theme_brush, win_color};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE},
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_NOFOCUSRECT},
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::GetFocus,
            Shell::ShellExecuteW,
            WindowsAndMessaging::*,
        },
    },
};

const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;

/// Layout metrics in logical (96 DPI) pixels, as in the Settings dialog.
const CLIENT_WIDTH: i32 = 440;
const MARGIN: i32 = 20;
const LINE: i32 = 18;
const LINK_HEIGHT: i32 = 22;
const BUTTON_HEIGHT: i32 = 30;
const CLOSE_WIDTH: i32 = 88;

const TITLE_ID: usize = 101;
const TEXT_ID: usize = 102;
const DIVIDER_ID: usize = 103;
const PROJECT_ID: usize = 110;
const LICENCES_ID: usize = 111;

/// The list of other people's work, beside the executable in a release.
const LICENCES_FILE: &str = "THIRD-PARTY-LICENSES.txt";

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);

struct Page {
    text: String,
    font: Option<HFONT>,
    title_font: Option<HFONT>,
    link_font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// `font`, underlined.
fn underlined(font: HFONT) -> Option<HFONT> {
    let mut spec = LOGFONTW::default();
    // SAFETY: GetObjectW writes at most the size given into the local
    // LOGFONTW, and CreateFontIndirectW only reads it.
    unsafe {
        let size = std::mem::size_of::<LOGFONTW>() as i32;
        if GetObjectW(HGDIOBJ(font.0), size, Some((&mut spec as *mut LOGFONTW).cast())) == 0 {
            return None;
        }
        spec.lfUnderline = 1;
        let made = CreateFontIndirectW(&spec);
        (!made.is_invalid()).then_some(made)
    }
}

/// Open a web page or a file with its usual program. `target` must not come
/// from the network.
pub(crate) fn open(target: String) {
    // Off the UI thread: starting a browser can take seconds.
    let _ = std::thread::Builder::new().name("underpass-open".into()).spawn(move || {
        let target = wide(&target);
        // SAFETY: COM is initialised for this thread only, as the shell asks
        // of a ShellExecute caller, and uninitialised at the end. The strings
        // are NUL-terminated and outlive the call.
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            ShellExecuteW(None, w!("open"), PCWSTR(target.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            if com.is_ok() {
                CoUninitialize();
            }
        }
    });
}

/// The licence list: the file a release puts beside the executable, or the
/// project's copy when there is none.
fn licences_target() -> String {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(LICENCES_FILE))
        .filter(|file| file.is_file())
        .map_or_else(
            || format!("{}/blob/main/{LICENCES_FILE}", underpass_version::PROJECT_URL),
            |file| file.display().to_string(),
        )
}

/// Show the dialog over `owner`, with `text` under the program's name.
pub(crate) fn show(owner: HWND, text: String) {
    // SAFETY: a query with no failure mode; zero means "unknown".
    let dpi = unsafe { GetDpiForWindow(owner).max(96) as i32 };
    // The fonts are created for this dialog and deleted below, once its
    // window is gone.
    let (font, title_font) = message_fonts(dpi);
    let link_font = font.and_then(underlined);
    let page = Page { text, font, title_font, link_font, dpi, client_height: 0 };
    let (_, created) = MODAL.run(owner, page, |hwnd| {
        let (dpi, client_height) = with_page(hwnd, |page| (page.dpi, page.client_height)).unwrap_or((96, 0));
        place_sized(hwnd, owner, dpi, CLIENT_WIDTH, client_height);
        // SAFETY: finds a control on the dialog's own new window; a failure
        // gives `None`.
        Ok(unsafe { GetDlgItem(hwnd, IDCANCEL.0) }.ok())
    });
    if let Err(e) = created {
        underpass_log::error!("the About dialog could not be created: {e}");
    }
    for font in [font, title_font, link_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassAbout",
    title: "About Underpass",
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
    let set_font = |control: HWND, font: Option<HFONT>| {
        if let Some(font) = font {
            // SAFETY: the font lives until this dialog is gone.
            unsafe { SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0)) };
        }
    };
    let inner = CLIENT_WIDTH - 2 * MARGIN;
    let plain = WINDOW_STYLE(SS_NOPREFIX);
    let mut y = MARGIN;
    let title = format!("Underpass {}", underpass_version::VERSION);
    let title = child(w!("STATIC"), &title, plain, (MARGIN, y, inner, LINE), TITLE_ID)?;
    set_font(title, page.title_font);
    y += LINE + 8;
    let height = page.text.lines().count() as i32 * LINE;
    child(w!("STATIC"), &page.text, plain, (MARGIN, y, inner, height), TEXT_ID)?;
    y += height + 6;
    let project = underpass_version::PROJECT_URL.trim_start_matches("https://");
    for (id, text, width) in [(PROJECT_ID, project, 230), (LICENCES_ID, "Open-source licences", 140)] {
        let style = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let link = child(w!("BUTTON"), text, style, (MARGIN - 2, y, width, LINK_HEIGHT), id)?;
        set_font(link, page.link_font);
        y += LINK_HEIGHT + 2;
    }
    y += 10;
    child(w!("STATIC"), "", WINDOW_STYLE(SS_OWNERDRAW), (MARGIN, y, inner, 1), DIVIDER_ID)?;
    y += 14;
    let close = child(
        w!("BUTTON"),
        "Close",
        WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
        (CLIENT_WIDTH - MARGIN - CLOSE_WIDTH, y, CLOSE_WIDTH, BUTTON_HEIGHT),
        IDCANCEL.0 as usize,
    )?;
    dialog_button::install(close, None).ok()?;
    page.client_height = px(y + BUTTON_HEIGHT + MARGIN);
    Some(())
}

/// Draw a link: underlined text that fits its button, and the focus mark.
///
/// # Safety
///
/// `item` must be the one of a WM_DRAWITEM being handled, so its DC and
/// control are live.
unsafe fn draw_link(item: &DRAWITEMSTRUCT) {
    // SAFETY: the DC is live by this function's contract; the font selected
    // is the one the control holds, and is selected out again.
    unsafe {
        let dc = item.hDC;
        FillRect(dc, &item.rcItem, theme_brush(dc, COLOR_BTNFACE));
        let mut text = [0u16; 128];
        let length = GetWindowTextW(item.hwndItem, &mut text) as usize;
        let font = SendMessageW(item.hwndItem, WM_GETFONT, WPARAM(0), LPARAM(0)).0;
        let previous = (font != 0).then(|| SelectObject(dc, HGDIOBJ(font as *mut _)));
        // The system's link blue is too dark on the dark background.
        let color = if theme::dark_theme() && !theme::high_contrast() {
            COLORREF(0x00ff_b46c)
        } else {
            win_color(COLOR_HOTLIGHT)
        };
        SetTextColor(dc, color);
        SetBkMode(dc, TRANSPARENT);
        let mut rect = item.rcItem;
        rect.left += 2;
        DrawTextW(dc, &mut text[..length], &mut rect, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
        if let Some(previous) = previous {
            SelectObject(dc, previous);
        }
        if item.itemState.0 & ODS_FOCUS.0 != 0 && item.itemState.0 & ODS_NOFOCUSRECT.0 == 0 {
            SetTextColor(dc, win_color(COLOR_BTNTEXT));
            let _ = DrawFocusRect(dc, &item.rcItem);
        }
    }
}

fn is_link(id: usize) -> bool {
    matches!(id, PROJECT_ID | LICENCES_ID)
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
        WM_CTLCOLORSTATIC => theme::control_colors(HDC(w.0 as *mut _), COLOR_BTNFACE, false),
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
                if is_link(item.CtlID as usize) {
                    draw_link(item);
                    return LRESULT(1);
                }
            }
            LRESULT(0)
        }
        // A hand over the links, as in a browser.
        // SAFETY: the WPARAM is the window under the pointer; a stale one has
        // id 0. IDC_HAND is a system cursor.
        WM_SETCURSOR if is_link(unsafe { GetDlgCtrlID(HWND(w.0 as *mut _)) } as usize) => unsafe {
            SetCursor(LoadCursorW(None, IDC_HAND).unwrap_or_default());
            LRESULT(1)
        },
        // Enter follows the link that has the focus, and otherwise closes.
        DM_GETDEFID => {
            // SAFETY: queries by handle; no focus gives id 0.
            let focused = unsafe { GetDlgCtrlID(GetFocus()) };
            let id = if is_link(focused as usize) { focused } else { IDCANCEL.0 };
            LRESULT(((DC_HASDEFID << 16) | id as u32) as isize)
        }
        WM_COMMAND => {
            let id = w.0 & 0xffff;
            if (w.0 >> 16) == BN_CLICKED as usize {
                match id {
                    PROJECT_ID => open(underpass_version::PROJECT_URL.to_string()),
                    LICENCES_ID => open(licences_target()),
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

    /// The real window, built but never shown.
    #[test]
    fn it_names_the_version_and_links_to_the_project() {
        let page = Page { text: "one\ntwo".into(), font: None, title_font: None, link_font: None, dpi: 96, client_height: 0 };
        let mut seen = Vec::new();
        let (page, _) = MODAL.run(HWND::default(), page, |hwnd| {
            for id in [TITLE_ID, TEXT_ID, PROJECT_ID, LICENCES_ID] {
                let mut text = [0u16; 128];
                // SAFETY: reads a control of this thread's own dialog.
                let n = unsafe { GetDlgItemTextW(hwnd, id as i32, &mut text) } as usize;
                seen.push(String::from_utf16_lossy(&text[..n]));
            }
            Err(windows::core::Error::empty())
        });
        assert_eq!(seen[0], format!("Underpass {}", underpass_version::VERSION));
        assert_eq!(seen[1], "one\ntwo");
        assert_eq!(seen[2], "github.com/kushanp/Underpass");
        assert_eq!(seen[3], "Open-source licences");
        assert!(page.client_height > 0);
    }

    #[test]
    fn without_the_file_the_licences_open_on_the_project_page() {
        // The test program has no licence file beside it.
        assert_eq!(licences_target(), "https://github.com/kushanp/Underpass/blob/main/THIRD-PARTY-LICENSES.txt");
    }
}
