//! Settings > Piece picking: how every torrent chooses which piece to ask
//! for next (PLAN-picking.md).
//!
//! It is built like `settings_dialog.rs`, whose window placement and fonts it
//! shares, and it edits a copy of the settings: the Settings dialog keeps
//! what it returns and saves it with everything else.

use crate::dialog_button;
use crate::icons;
use crate::settings_dialog::{message_fonts, place};
use crate::theme::{self, theme_brush};
use underpass_core::{OrderChoice, PickerSettings};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{BST_CHECKED, DRAWITEMSTRUCT, EM_SETSEL},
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
const CLIENT_WIDTH: i32 = crate::settings_dialog::CLIENT_WIDTH;
const MARGIN: i32 = 20;
const LABEL_WIDTH: i32 = 170;
const FIELD_X: i32 = MARGIN + LABEL_WIDTH + 12;
const FIELD_WIDTH: i32 = CLIENT_WIDTH - MARGIN - FIELD_X;
const NUMBER_WIDTH: i32 = 100;
const ROW: i32 = 34;
const SECTION_GAP: i32 = 14;
const CONTROL_HEIGHT: i32 = 26;
const BUTTON_HEIGHT: i32 = 30;
const SAVE_WIDTH: i32 = 100;
const CANCEL_WIDTH: i32 = 88;
const GAP: i32 = 8;
const COMBO_DROP_HEIGHT: i32 = 160;

const SECTION_ID: usize = 100;
const LABEL_ID: usize = 101;
const NOTE_ID: usize = 102;
const DIVIDER_ID: usize = 103;
/// Inputs from here up take the field background.
const FIRST_INPUT_ID: usize = 110;
const ORDER_ID: usize = 110;
const WINDOW_ID: usize = 111;
const RANDOM_FIRST_ID: usize = 112;
/// Checkboxes sit on the dialog's background.
const RANDOM_TIES_ID: usize = 113;
const EXACT_ID: usize = 114;
const FIRST_LAST_ID: usize = 115;
const SPEED_CLASSES_ID: usize = 116;
const STREAM_ID: usize = 117;
const READ_AHEAD_ID: usize = 118;
const FAST_EXTENSION_ID: usize = 119;
const CHECKBOXES: [usize; 5] = [RANDOM_TIES_ID, EXACT_ID, FIRST_LAST_ID, SPEED_CLASSES_ID, STREAM_ID];

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);

/// The picking settings in a sentence, for the Settings dialog's summary.
pub(crate) fn summary(p: &PickerSettings, orders: &[OrderChoice]) -> String {
    let order = orders
        .iter()
        .find(|o| o.id == p.order)
        .map_or(p.order.as_str(), |o| o.name.as_str());
    let mut parts = vec![order.to_string()];
    if p.order == underpass_core::picking::ORDER_SEQUENTIAL {
        parts[0] = format!("{order} ({} at a time)", p.sequential_window);
    }
    if p.first_last {
        parts.push("first and last pieces".into());
    }
    if p.stream {
        parts.push(format!("streaming {} ahead", p.read_ahead));
    }
    if p.random_first > 0 {
        parts.push(format!("{} random first", p.random_first));
    }
    if p.random_ties {
        parts.push("random ties".into());
    }
    if p.exact_availability {
        parts.push("exact counts".into());
    }
    if p.speed_classes {
        parts.push("speed classes".into());
    }
    if !p.fast_extension {
        parts.push("no fast extension".into());
    }
    parts.join(", ")
}

/// What the fields hold, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Form {
    order: usize,
    window: String,
    random_first: String,
    random_ties: bool,
    exact: bool,
    first_last: bool,
    speed_classes: bool,
    fast_extension: bool,
    stream: bool,
    read_ahead: String,
}

/// Check the form against the orders listed. The field named in an error
/// is the one to fix.
fn parse_form(form: &Form, orders: &[OrderChoice], current: &PickerSettings) -> Result<PickerSettings, (usize, String)> {
    let order = orders
        .get(form.order)
        .map_or_else(|| current.order.clone(), |o| o.id.clone());
    let sequential_window = form
        .window
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=PickerSettings::MAX_WINDOW).contains(n))
        .ok_or_else(|| {
            (
                WINDOW_ID,
                format!("Enter a window from 1 to {} pieces.", PickerSettings::MAX_WINDOW),
            )
        })?;
    let random_first = match form.random_first.trim() {
        "" => 0,
        text => text
            .parse::<u32>()
            .ok()
            .filter(|n| *n <= PickerSettings::MAX_RANDOM_FIRST)
            .ok_or_else(|| {
                (
                    RANDOM_FIRST_ID,
                    format!(
                        "Enter a number of random first pieces from 0 to {}.",
                        PickerSettings::MAX_RANDOM_FIRST
                    ),
                )
            })?,
    };
    let read_ahead = form
        .read_ahead
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=PickerSettings::MAX_READ_AHEAD).contains(n))
        .ok_or_else(|| {
            (
                READ_AHEAD_ID,
                format!("Enter a read-ahead from 1 to {} pieces.", PickerSettings::MAX_READ_AHEAD),
            )
        })?;
    Ok(PickerSettings {
        order,
        sequential_window,
        random_first,
        random_ties: form.random_ties,
        exact_availability: form.exact,
        first_last: form.first_last,
        speed_classes: form.speed_classes,
        fast_extension: form.fast_extension,
        stream: form.stream,
        read_ahead,
        // Set per torrent, not in this dialog.
        super_seed: current.super_seed,
    })
}

struct Page<'a> {
    current: &'a PickerSettings,
    orders: &'a [OrderChoice],
    result: Option<PickerSettings>,
    font: Option<HFONT>,
    section_font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Show the dialog over `owner`. Returns the edited settings, or `None` when
/// it was cancelled.
pub(crate) fn show(owner: HWND, current: &PickerSettings, orders: &[OrderChoice]) -> Option<PickerSettings> {
    let mut page = Page {
        current,
        orders,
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
        place(hwnd, owner, dpi, client_height);
        // SAFETY: a lookup of a control on the dialog's own new window.
        Ok(unsafe { GetDlgItem(hwnd, ORDER_ID as i32) }.ok())
    });
    for font in [page.font, page.section_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    page.result
}

/// The dialog's window: class, caption and styles.
const MODAL: crate::dialog::Modal<'static> = crate::dialog::Modal {
    class: "UnderpassPiecePicking",
    title: "Piece picking",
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
        // SAFETY: `text` is NUL-terminated and outlives the call, which
        // copies it; the class is a static `w!` name, the parent is the
        // dialog's own window, and WM_SETFONT carries a handle, not a pointer.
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
    let check = |text: &str, checked: bool, y: i32, id: usize| {
        let control = button(
            text,
            WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            (MARGIN + 12, y, CLIENT_WIDTH - 2 * MARGIN - 12, CONTROL_HEIGHT),
            id,
            None,
        )?;
        // SAFETY: BM_SETCHECK on the checkbox just made takes a plain state.
        unsafe { SendMessageW(control, BM_SETCHECK, WPARAM(usize::from(checked)), LPARAM(0)) };
        Some(control)
    };
    let label_style = WINDOW_STYLE(SS_CENTERIMAGE | SS_NOPREFIX | SS_ENDELLIPSIS);
    let section = |text: &str, y: i32| {
        let control = child(
            w!("STATIC"),
            text,
            label_style,
            (MARGIN, y, CLIENT_WIDTH - 2 * MARGIN, 22),
            SECTION_ID,
        )?;
        if let Some(font) = page.section_font {
            // SAFETY: WM_SETFONT carries a font handle, not a pointer.
            unsafe { SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0)) };
        }
        Some(control)
    };
    let label = |text: &str, y: i32| {
        child(
            w!("STATIC"),
            text,
            label_style,
            (MARGIN + 12, y, LABEL_WIDTH - 12, CONTROL_HEIGHT),
            LABEL_ID,
        )
    };
    let note = |text: &str, x: i32, y: i32, width: i32| {
        child(w!("STATIC"), text, label_style, (x, y, width, CONTROL_HEIGHT), NOTE_ID)
    };
    let number = |text: &str, y: i32, id: usize| {
        child(
            w!("EDIT"),
            text,
            WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_NUMBER as u32),
            (FIELD_X, y, NUMBER_WIDTH, CONTROL_HEIGHT),
            id,
        )
    };

    let current = page.current;
    let number_note_x = FIELD_X + NUMBER_WIDTH + GAP;
    let number_note_width = FIELD_WIDTH - NUMBER_WIDTH - GAP;
    let mut y = MARGIN - 4;

    section("Order", y)?;
    y += 26;
    label("Piece order", y)?;
    let combo = child(
        w!("COMBOBOX"),
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        (FIELD_X, y, FIELD_WIDTH, COMBO_DROP_HEIGHT),
        ORDER_ID,
    )?;
    for order in page.orders {
        let name = wide(&order.name);
        // SAFETY: `name` is NUL-terminated and alive for the call, and the
        // combo box is not owner-drawn, so CB_ADDSTRING copies it.
        unsafe { SendMessageW(combo, CB_ADDSTRING, WPARAM(0), LPARAM(name.as_ptr() as isize)) };
    }
    let selected = page.orders.iter().position(|o| o.id == current.order).unwrap_or(0);
    // SAFETY: CB_SETCURSEL takes an index, not a pointer.
    unsafe { SendMessageW(combo, CB_SETCURSEL, WPARAM(selected), LPARAM(0)) };
    y += ROW;
    label("Sequential window", y)?;
    number(&current.sequential_window.to_string(), y, WINDOW_ID)?;
    note("pieces at a time; 1 is strictly in order", number_note_x, y, number_note_width)?;
    y += ROW - 4;
    note(
        "Rarest first spreads pieces through the swarm. Sequential lets a video play while it downloads.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW;
    check(
        "Fetch the first and last pieces of each file first",
        current.first_last,
        y,
        FIRST_LAST_ID,
    )?;
    y += ROW - 4;
    note(
        "1% of the file at each end, for an early preview; then the order above.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW - 4;
    note(
        "A torrent can differ: right-click it > Piece picking.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW + SECTION_GAP - 8;

    section("Randomness", y)?;
    y += 26;
    label("Random first pieces", y)?;
    number(&current.random_first.to_string(), y, RANDOM_FIRST_ID)?;
    note("0: off", number_note_x, y, number_note_width)?;
    y += ROW - 4;
    note(
        "Taken at random, not rarest, so there is something to upload sooner.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW;
    check(
        "Break ties between equally good pieces at random",
        current.random_ties,
        y,
        RANDOM_TIES_ID,
    )?;
    y += ROW + SECTION_GAP;

    section("Availability", y)?;
    y += 26;
    check(
        "Count how many peers have each piece exactly",
        current.exact_availability,
        y,
        EXACT_ID,
    )?;
    y += ROW - 4;
    note(
        "Off: estimated from recent sightings, in fixed memory. On: 2 bytes a piece.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW + SECTION_GAP;

    section("Streaming", y)?;
    y += 26;
    check(
        "Stream: fetch the pieces just past the first missing one in time",
        current.stream,
        y,
        STREAM_ID,
    )?;
    y += ROW;
    label("Read-ahead", y)?;
    number(&current.read_ahead.to_string(), y, READ_AHEAD_ID)?;
    note("pieces past the first missing one", number_note_x, y, number_note_width)?;
    y += ROW - 4;
    note(
        "Late ones are also asked of a faster peer. Usually set per torrent.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW + SECTION_GAP;

    section("Peers", y)?;
    y += 26;
    check(
        "Keep slow peers off pieces that fast peers started",
        current.speed_classes,
        y,
        SPEED_CLASSES_ID,
    )?;
    y += ROW - 4;
    note(
        "Peers are fast, medium or slow by how long a piece takes them.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW;
    check(
        "Use the fast extension with peers that offer it",
        current.fast_extension,
        y,
        FAST_EXTENSION_ID,
    )?;
    y += ROW - 4;
    note(
        "Faster recovery from refused requests. Applies to new connections.",
        MARGIN + 12,
        y,
        CLIENT_WIDTH - 2 * MARGIN - 12,
    )?;
    y += ROW + SECTION_GAP;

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
    // SAFETY: a lookup on the dialog's window; a stale handle makes it fail.
    unsafe { GetDlgItem(hwnd, id as i32) }.unwrap_or_default()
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

fn checked(hwnd: HWND, id: usize) -> bool {
    // SAFETY: BM_GETCHECK takes no pointer.
    unsafe { SendMessageW(item(hwnd, id), BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0 == BST_CHECKED.0 as isize
}

fn read_form(hwnd: HWND) -> Form {
    // SAFETY: CB_GETCURSEL takes no pointer.
    let index = unsafe { SendMessageW(item(hwnd, ORDER_ID), CB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
    Form {
        order: usize::try_from(index).unwrap_or(0),
        window: text_of(item(hwnd, WINDOW_ID)),
        random_first: text_of(item(hwnd, RANDOM_FIRST_ID)),
        random_ties: checked(hwnd, RANDOM_TIES_ID),
        exact: checked(hwnd, EXACT_ID),
        first_last: checked(hwnd, FIRST_LAST_ID),
        speed_classes: checked(hwnd, SPEED_CLASSES_ID),
        fast_extension: checked(hwnd, FAST_EXTENSION_ID),
        stream: checked(hwnd, STREAM_ID),
        read_ahead: text_of(item(hwnd, READ_AHEAD_ID)),
    }
}

fn accept(hwnd: HWND) {
    let form = read_form(hwnd);
    let parsed = with_page(hwnd, |page| {
        let settings = parse_form(&form, page.orders, page.current)?;
        page.result = Some(settings);
        Ok(())
    });
    match parsed {
        None => {}
        Some(Ok(())) => {
            // SAFETY: closes the dialog's own window; no page borrow is held
            // here, and the messages this sends need none.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        Some(Err((id, message))) => {
            let body = wide(&message);
            // SAFETY: `body` is NUL-terminated and outlives the message box;
            // the title is a static `w!` string. EM_SETSEL takes plain
            // offsets.
            unsafe {
                theme::message_box(
                    hwnd,
                    PCWSTR(body.as_ptr()),
                    w!("Piece picking"),
                    MB_OK | MB_ICONWARNING,
                );
                let field = item(hwnd, id);
                let _ = SetFocus(field);
                SendMessageW(field, EM_SETSEL, WPARAM(0), LPARAM(-1));
            }
        }
    }
}

/// The piece-picking dialog's window procedure.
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
            // SAFETY: `l` is the asking control's handle, only queried for
            // its id.
            let id = unsafe { GetDlgCtrlID(control) } as usize;
            let background = if msg == WM_CTLCOLORSTATIC
                && (id < FIRST_INPUT_ID || CHECKBOXES.contains(&id))
            {
                COLOR_BTNFACE
            } else {
                COLOR_WINDOW
            };
            theme::control_colors(HDC(w.0 as *mut _), background, id == NOTE_ID)
        }
        WM_DRAWITEM => {
            // SAFETY: `l` is WM_DRAWITEM's LPARAM: a DRAWITEMSTRUCT the
            // system owns for the duration of this message.
            let item = unsafe { &*(l.0 as *const DRAWITEMSTRUCT) };
            if item.CtlID as usize == DIVIDER_ID {
                // SAFETY: fills the item's rectangle on the DC the system
                // lent for this message, with a shared brush.
                unsafe { FillRect(item.hDC, &item.rcItem, theme_brush(item.hDC, COLOR_BTNSHADOW)) };
                return LRESULT(1);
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
                        // SAFETY: closes the dialog's own window; no page
                        // borrow is held here.
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        // SAFETY: hands the message on with the parameters Windows gave it.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use underpass_core::picking::{ORDER_RAREST, ORDER_SEQUENTIAL};

    fn orders() -> Vec<OrderChoice> {
        [(ORDER_RAREST, "Rarest first"), (ORDER_SEQUENTIAL, "Sequential")]
            .into_iter()
            .map(|(id, name)| OrderChoice { id: id.into(), name: name.into() })
            .collect()
    }

    fn form_of(p: &PickerSettings) -> Form {
        Form {
            order: orders().iter().position(|o| o.id == p.order).unwrap(),
            window: p.sequential_window.to_string(),
            random_first: p.random_first.to_string(),
            random_ties: p.random_ties,
            exact: p.exact_availability,
            first_last: p.first_last,
            speed_classes: p.speed_classes,
            fast_extension: p.fast_extension,
            stream: p.stream,
            read_ahead: p.read_ahead.to_string(),
        }
    }

    #[test]
    fn an_untouched_form_gives_back_the_settings() {
        let p = PickerSettings::default();
        assert_eq!(parse_form(&form_of(&p), &orders(), &p), Ok(p));
    }

    #[test]
    fn numbers_out_of_range_name_their_field() {
        let p = PickerSettings::default();
        let mut form = form_of(&p);
        form.window = "0".into();
        assert_eq!(parse_form(&form, &orders(), &p).unwrap_err().0, WINDOW_ID);
        form.window = "8".into();
        form.random_first = "65".into();
        assert_eq!(parse_form(&form, &orders(), &p).unwrap_err().0, RANDOM_FIRST_ID);
        form.random_first = "".into();
        assert_eq!(parse_form(&form, &orders(), &p).unwrap().random_first, 0);
    }

    #[test]
    fn the_summary_names_the_order_and_options() {
        let mut p = PickerSettings::default();
        assert_eq!(summary(&p, &orders()), "Rarest first, 4 random first, random ties");
        p.order = ORDER_SEQUENTIAL.into();
        p.random_first = 0;
        p.random_ties = false;
        p.exact_availability = true;
        p.first_last = true;
        assert_eq!(
            summary(&p, &orders()),
            "Sequential (8 at a time), first and last pieces, exact counts"
        );
    }
}
