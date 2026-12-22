//! Options > Settings: the download folder, speed limits, connections, the
//! RPC server and the theme in one dialog (FR-55, FR-56).
//!
//! It is built the same way as `plugin_settings.rs`: a popup of standard
//! child controls, laid out in logical pixels scaled by the owner's DPI, with
//! the system message font. The engine validates nothing: the dialog checks
//! every field before it sends one `ApplySettings` with the whole edited set.

use crate::dialog::{choose_folder, DialogResult};
use crate::dialog_button;
use crate::icons;
use crate::limits_dialog::{hours_text, parse_hours, parse_ratio, ratio_text};
use crate::model::Command;
use crate::theme::{self, theme_brush};
use underpass_core::{EncryptionMode, PickerSettings, SeedDefaults, Tuning};
use underpass_model::{Settings, SizeUnits, SpeedUnits, ThemeChoice, StartWithWindows, Units, WindowBehaviour};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{BST_CHECKED, DRAWITEMSTRUCT, EM_SETSEL},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::*,
        },
    },
};

/// Static-control styles (SS_*), which live in a windows feature this crate
/// does not enable.
const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const SS_ENDELLIPSIS: u32 = 0x4000;

/// Layout metrics in logical (96 DPI) pixels.
pub(crate) const CLIENT_WIDTH: i32 = 540;
const MARGIN: i32 = 20;
const LABEL_WIDTH: i32 = 170;
const FIELD_X: i32 = MARGIN + LABEL_WIDTH + 12;
const FIELD_WIDTH: i32 = CLIENT_WIDTH - MARGIN - FIELD_X;
const NUMBER_WIDTH: i32 = 100;
/// The default seeding limits share a row.
const SEED_WIDTH: i32 = 64;
const SEED_NOTE_WIDTH: i32 = 92;
const ROW: i32 = 30;
const SECTION_GAP: i32 = 8;
const CONTROL_HEIGHT: i32 = 26;
const BUTTON_HEIGHT: i32 = 30;
const SAVE_WIDTH: i32 = 126;
const CANCEL_WIDTH: i32 = 88;
const BROWSE_WIDTH: i32 = 130;
const TOKEN_BUTTON_WIDTH: i32 = 120;
const GAP: i32 = 8;
/// A drop-down list's height includes its open list.
const COMBO_DROP_HEIGHT: i32 = 160;

const SECTION_ID: usize = 100;
const LABEL_ID: usize = 101;
const NOTE_ID: usize = 102;
const DIVIDER_ID: usize = 103;
const TOKEN_STATUS_ID: usize = 104;
/// The piece-picking summary beside its button.
const PICKING_SUMMARY_ID: usize = 105;
/// The advanced values' summary beside its button.
const ADVANCED_SUMMARY_ID: usize = 106;
/// The limit labels, which name the unit the fields are in.
const DOWNLOAD_LABEL_ID: usize = 107;
const UPLOAD_LABEL_ID: usize = 108;
/// Inputs from here up: a read-only edit at or above it keeps the field
/// background rather than the dialog's.
const FIRST_INPUT_ID: usize = 110;
const FOLDER_ID: usize = 110;
const BROWSE_ID: usize = 111;
const DOWNLOAD_ID: usize = 112;
const UPLOAD_ID: usize = 113;
const ENCRYPTION_ID: usize = 114;
const CONNECTIONS_ID: usize = 115;
const LISTEN_PORT_ID: usize = 116;
const RPC_ENABLED_ID: usize = 117;
const RPC_PORT_ID: usize = 118;
const NEW_TOKEN_ID: usize = 119;
const TOKEN_TEXT_ID: usize = 120;
const THEME_ID: usize = 121;
const PICKING_ID: usize = 122;
const ADVANCED_ID: usize = 123;
const SIZE_UNITS_ID: usize = 124;
const SPEED_UNITS_ID: usize = 125;
const SEED_RATIO_ID: usize = 126;
const SEED_HOURS_ID: usize = 127;
const BEHAVIOUR_ID: usize = 128;

const WINDOW_STYLE_BITS: WINDOW_STYLE =
    WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);
const WINDOW_EX_STYLE_BITS: WINDOW_EX_STYLE = WS_EX_DLGMODALFRAME;

/// The theme choices, in list order, with their labels.
const THEMES: [(ThemeChoice, &str); 3] = [
    (ThemeChoice::System, "Same as Windows"),
    (ThemeChoice::Light, "Light"),
    (ThemeChoice::Dark, "Dark"),
];

/// The size units, in list order, with their labels.
const SIZE_UNITS: [(SizeUnits, &str); 3] = [
    (SizeUnits::Windows, "KB, MB (1024)"),
    (SizeUnits::Binary, "KiB, MiB (1024)"),
    (SizeUnits::Decimal, "kB, MB (1000)"),
];

/// The speed units, in list order, with their labels.
const SPEED_UNITS: [(SpeedUnits, &str); 2] = [
    (SpeedUnits::SameAsSize, "Same as sizes"),
    (SpeedUnits::Bits, "Bits (kbps, Mbps)"),
];

/// The encryption modes, in list order, with their labels.
const ENCRYPTIONS: [(EncryptionMode, &str); 3] = [
    (EncryptionMode::Preferred, "Preferred (encrypt when the peer can)"),
    (EncryptionMode::Required, "Required (encrypted peers only)"),
    (EncryptionMode::Off, "Off (plain connections only)"),
];

/// The field a validation message is about, so the dialog can focus it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    Folder,
    Download,
    Upload,
    SeedRatio,
    SeedHours,
    Connections,
    ListenPort,
    RpcPort,
}

impl Input {
    fn id(self) -> usize {
        match self {
            Self::Folder => FOLDER_ID,
            Self::Download => DOWNLOAD_ID,
            Self::Upload => UPLOAD_ID,
            Self::SeedRatio => SEED_RATIO_ID,
            Self::SeedHours => SEED_HOURS_ID,
            Self::Connections => CONNECTIONS_ID,
            Self::ListenPort => LISTEN_PORT_ID,
            Self::RpcPort => RPC_PORT_ID,
        }
    }
}

/// What the dialog's fields hold, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Form {
    folder: String,
    download: String,
    upload: String,
    seed_ratio: String,
    seed_hours: String,
    encryption: EncryptionMode,
    connections: String,
    listen_port: String,
    rpc_enabled: bool,
    rpc_port: String,
    theme: ThemeChoice,
    /// The units chosen, which the limit fields are in.
    units: Units,
    /// Edited in its own dialog, as are the two below.
    window: WindowBehaviour,
    /// Edited in its own dialog, so it is kept whole rather than as text.
    picking: PickerSettings,
    /// The same, for the advanced values.
    tuning: Tuning,
}

impl Form {
    fn from_settings(s: &Settings) -> Self {
        Self {
            folder: s.default_download_dir.clone().unwrap_or_default(),
            download: limit_text(s.download_limit, s.units),
            upload: limit_text(s.upload_limit, s.units),
            seed_ratio: ratio_text(s.seeding.ratio),
            seed_hours: hours_text(s.seeding.seconds),
            encryption: s.encryption,
            connections: s.max_connections.to_string(),
            listen_port: s.listen_port.to_string(),
            rpc_enabled: s.rpc_enabled,
            rpc_port: s.rpc_port.to_string(),
            theme: s.theme,
            units: s.units,
            window: s.window,
            picking: s.picking.clone(),
            tuning: s.tuning.clone(),
        }
    }
}

/// A limit in bytes per second as the field shows it: whole units
/// ([`Units::limit_unit`]), or empty for no limit.
pub(crate) fn limit_text(limit: Option<u64>, units: Units) -> String {
    limit.map(|b| (b / units.limit_unit().1).max(1).to_string()).unwrap_or_default()
}

/// A limit field back in bytes per second. Empty or 0 is no limit. A field
/// left as it was keeps the exact saved value, which may not be whole units.
pub(crate) fn parse_limit(text: &str, saved: Option<u64>, units: Units) -> Result<Option<u64>, String> {
    let text = text.trim();
    let (unit, bytes) = units.limit_unit();
    if text == limit_text(saved, units) {
        return Ok(saved);
    }
    if text.is_empty() {
        return Ok(None);
    }
    let value: u64 = text
        .parse()
        .map_err(|_| format!("Enter a whole number of {unit}, or leave it empty for no limit."))?;
    if value == 0 {
        return Ok(None);
    }
    value.checked_mul(bytes)
        .map(Some)
        .ok_or_else(|| "That limit is too large.".to_string())
}

fn parse_port(text: &str) -> Result<u16, String> {
    text.trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| "Enter a port from 1 to 65535.".to_string())
}

/// Check every field and build the settings to save, or say which field is
/// wrong and why. `limits` are the download and upload limits the fields
/// were last filled from.
fn parse_form(
    form: &Form,
    saved: &Settings,
    limits: (Option<u64>, Option<u64>),
) -> Result<Settings, (Input, String)> {
    let folder = form.folder.trim();
    let default_download_dir = if folder.is_empty() {
        None
    } else if std::path::Path::new(folder).is_absolute() {
        Some(folder.to_string())
    } else {
        return Err((
            Input::Folder,
            "Enter a full folder path, such as D:\\Downloads, or leave it empty to be asked each time."
                .into(),
        ));
    };
    let download_limit =
        parse_limit(&form.download, limits.0, form.units).map_err(|e| (Input::Download, e))?;
    let upload_limit =
        parse_limit(&form.upload, limits.1, form.units).map_err(|e| (Input::Upload, e))?;
    let seeding = SeedDefaults {
        ratio: parse_ratio(&form.seed_ratio, saved.seeding.ratio).map_err(|e| (Input::SeedRatio, e))?,
        seconds: parse_hours(&form.seed_hours, saved.seeding.seconds).map_err(|e| (Input::SeedHours, e))?,
    };
    let max_connections = form
        .connections
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=65_535).contains(n))
        .ok_or_else(|| {
            (
                Input::Connections,
                "Enter a number of connections from 1 to 65535.".to_string(),
            )
        })?;
    let listen_port = parse_port(&form.listen_port).map_err(|e| (Input::ListenPort, e))?;
    let rpc_port = parse_port(&form.rpc_port).map_err(|e| (Input::RpcPort, e))?;
    if form.rpc_enabled && rpc_port == listen_port {
        return Err((
            Input::RpcPort,
            "The RPC server needs a different port from the one peers connect to.".into(),
        ));
    }
    Ok(Settings {
        default_download_dir,
        download_limit,
        upload_limit,
        seeding,
        encryption: form.encryption,
        listen_port,
        max_connections,
        rpc_enabled: form.rpc_enabled,
        rpc_port,
        rpc_token_set: saved.rpc_token_set,
        theme: form.theme,
        units: form.units,
        window: form.window,
        picking: form.picking.clone(),
        orders: saved.orders.clone(),
        tuning: form.tuning.clone(),
    })
}

/// A limit field's label, naming the unit it is in.
pub(crate) fn limit_caption(what: &str, units: Units) -> String {
    format!("{what} ({})", units.limit_unit().0)
}

/// The token line under Remote control.
fn token_status(set: bool) -> &'static str {
    if set {
        "A token is saved"
    } else {
        "Not made yet"
    }
}

struct Page<'a> {
    saved: &'a Settings,
    /// To ask the engine for a new RPC token.
    commands: &'a underpass_model::CommandSender,
    /// The command to send, once Save has passed validation.
    result: Option<Command>,
    /// The stored form of a token made in this dialog.
    new_token_hash: Option<String>,
    /// The piece-picking settings as last edited in their dialog.
    picking: PickerSettings,
    /// The advanced values as last edited in their dialog.
    tuning: Tuning,
    /// What closing and minimising do, and whether Windows starts Underpass,
    /// as last edited in their dialog.
    window: WindowBehaviour,
    start: StartWithWindows,
    /// How it was when the dialog opened.
    saved_start: StartWithWindows,
    /// The units the limit fields are in now.
    units: Units,
    /// The limits those fields were last filled from, in bytes per second,
    /// so that changing the units does not round them.
    limits: (Option<u64>, Option<u64>),
    font: Option<HFONT>,
    section_font: Option<HFONT>,
    dpi: i32,
    client_height: i32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Show the dialog over `owner`. Returns the command to send, or `None` when
/// it was cancelled.
pub(crate) fn show(owner: HWND, saved: &Settings, commands: &underpass_model::CommandSender) -> Option<Command> {
    let start = crate::startup::current();
    let mut page = Page {
        saved,
        commands,
        result: None,
        new_token_hash: None,
        picking: saved.picking.clone(),
        tuning: saved.tuning.clone(),
        window: saved.window,
        start,
        saved_start: start,
        units: saved.units,
        limits: (saved.download_limit, saved.upload_limit),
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
        Ok(unsafe { GetDlgItem(hwnd, FOLDER_ID as i32) }.ok())
    });
    for font in [page.font, page.section_font].into_iter().flatten() {
        // SAFETY: the fonts were made above and nothing uses them now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    page.result
}

/// The system message font and a semibold one for the section headings.
/// The caller owns the fonts and deletes them once nothing uses them.
pub(crate) fn message_fonts(dpi: i32) -> (Option<HFONT>, Option<HFONT>) {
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
    spec.lfWeight = FW_SEMIBOLD.0 as i32;
    // SAFETY: as above.
    let section = unsafe { CreateFontIndirectW(&spec) };
    (
        (!body.is_invalid()).then_some(body),
        (!section.is_invalid()).then_some(section),
    )
}

/// Size the window to its content and centre it over the owner, kept inside
/// the owner's monitor.
pub(crate) fn place(hwnd: HWND, owner: HWND, dpi: i32, client_height: i32) {
    place_sized(hwnd, owner, dpi, CLIENT_WIDTH, client_height);
}

/// [`place`] for a dialog `client_width` logical pixels wide.
pub(crate) fn place_sized(hwnd: HWND, owner: HWND, dpi: i32, client_width: i32, client_height: i32) {
    let mut frame = RECT {
        right: client_width * dpi / 96,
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
    class: "UnderpassSettings",
    title: "Settings",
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

/// Build every control, top to bottom.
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
        dialog_button::install_with_accent(control, icon, id == IDOK.0 as usize).ok()?;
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
        child(
            w!("STATIC"),
            text,
            label_style,
            (x, y, width, CONTROL_HEIGHT),
            NOTE_ID,
        )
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
    let combo_at = |items: &[&str], selected: usize, x: i32, y: i32, width: i32, id: usize| {
        let control = child(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            (x, y, width, COMBO_DROP_HEIGHT),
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
    let combo = |items: &[&str], selected, y, id| combo_at(items, selected, FIELD_X, y, FIELD_WIDTH, id);

    let form = Form::from_settings(page.saved);
    let number_note_x = FIELD_X + NUMBER_WIDTH + GAP;
    let number_note_width = FIELD_WIDTH - NUMBER_WIDTH - GAP;
    let mut y = MARGIN - 4;

    section("Downloads", y)?;
    y += 26;
    label("Folder (blank: ask)", y)?;
    let folder_width = FIELD_WIDTH - BROWSE_WIDTH - GAP;
    edit(&form.folder, FIELD_X, y, folder_width, FOLDER_ID, false)?;
    button(
        "Browse…",
        WINDOW_STYLE(0),
        (FIELD_X + folder_width + GAP, y, BROWSE_WIDTH, CONTROL_HEIGHT),
        BROWSE_ID,
        Some(&icons::FOLDER_OPEN),
    )?;
    y += ROW;
    label("Piece picking", y)?;
    let summary_width = FIELD_WIDTH - BROWSE_WIDTH - GAP;
    child(
        w!("STATIC"),
        &crate::picking_dialog::summary(&page.picking, &page.saved.orders),
        label_style,
        (FIELD_X, y, summary_width, CONTROL_HEIGHT),
        PICKING_SUMMARY_ID,
    )?;
    button(
        "Piece picking…",
        WINDOW_STYLE(0),
        (FIELD_X + summary_width + GAP, y, BROWSE_WIDTH, CONTROL_HEIGHT),
        PICKING_ID,
        None,
    )?;
    y += ROW;
    label("Advanced", y)?;
    child(
        w!("STATIC"),
        &crate::advanced_dialog::summary(&page.tuning),
        label_style,
        (FIELD_X, y, summary_width, CONTROL_HEIGHT),
        ADVANCED_SUMMARY_ID,
    )?;
    button(
        "Advanced…",
        WINDOW_STYLE(0),
        (FIELD_X + summary_width + GAP, y, BROWSE_WIDTH, CONTROL_HEIGHT),
        ADVANCED_ID,
        None,
    )?;
    y += ROW + SECTION_GAP;

    section("Limits", y)?;
    y += 26;
    let limit_label = |text: &str, y: i32, id: usize| {
        child(w!("STATIC"), text, label_style, (MARGIN + 12, y, LABEL_WIDTH - 12, CONTROL_HEIGHT), id)
    };
    limit_label(&limit_caption("Download", form.units), y, DOWNLOAD_LABEL_ID)?;
    edit(&form.download, FIELD_X, y, NUMBER_WIDTH, DOWNLOAD_ID, true)?;
    note("Blank or 0: unlimited", number_note_x, y, number_note_width)?;
    y += ROW;
    limit_label(&limit_caption("Upload", form.units), y, UPLOAD_LABEL_ID)?;
    edit(&form.upload, FIELD_X, y, NUMBER_WIDTH, UPLOAD_ID, true)?;
    y += ROW;
    // Both on one row: "[1.5] ratio, or after [24] hours".
    label("Stop seeding at", y)?;
    let hours_x = FIELD_X + SEED_WIDTH + GAP + SEED_NOTE_WIDTH;
    edit(&form.seed_ratio, FIELD_X, y, SEED_WIDTH, SEED_RATIO_ID, false)?;
    note("ratio, or after", FIELD_X + SEED_WIDTH + GAP, y, SEED_NOTE_WIDTH)?;
    edit(&form.seed_hours, hours_x, y, SEED_WIDTH, SEED_HOURS_ID, false)?;
    note("hours", hours_x + SEED_WIDTH + GAP, y, FIELD_X + FIELD_WIDTH - hours_x - SEED_WIDTH - GAP)?;
    y += ROW + SECTION_GAP;

    section("Connections", y)?;
    y += 26;
    label("Protocol encryption", y)?;
    let labels: Vec<&str> = ENCRYPTIONS.iter().map(|(_, l)| *l).collect();
    let selected = ENCRYPTIONS.iter().position(|(m, _)| *m == form.encryption).unwrap_or(0);
    combo(&labels, selected, y, ENCRYPTION_ID)?;
    y += ROW;
    label("Maximum connections", y)?;
    edit(&form.connections, FIELD_X, y, NUMBER_WIDTH, CONNECTIONS_ID, true)?;
    note("Across every torrent", number_note_x, y, number_note_width)?;
    y += ROW;
    label("Listening port", y)?;
    edit(&form.listen_port, FIELD_X, y, NUMBER_WIDTH, LISTEN_PORT_ID, true)?;
    note("Used from the next start", number_note_x, y, number_note_width)?;
    y += ROW + SECTION_GAP;

    section("Remote control", y)?;
    y += 26;
    let check = button(
        "Run the RPC server on this computer (127.0.0.1)",
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        (MARGIN + 12, y, CLIENT_WIDTH - 2 * MARGIN - 12, CONTROL_HEIGHT),
        RPC_ENABLED_ID,
        None,
    )?;
    // SAFETY: BM_SETCHECK on the checkbox just made takes a plain state.
    unsafe { SendMessageW(check, BM_SETCHECK, WPARAM(usize::from(form.rpc_enabled)), LPARAM(0)) };
    y += ROW;
    let rpc_label = |text, y| child(w!("STATIC"), text, label_style,
        (MARGIN + 32, y, LABEL_WIDTH - 32, CONTROL_HEIGHT), LABEL_ID);
    note("Applies when remote control is enabled", MARGIN + 32, y, CLIENT_WIDTH - 2 * MARGIN - 32)?;
    y += CONTROL_HEIGHT;
    rpc_label("RPC port", y)?;
    edit(&form.rpc_port, FIELD_X, y, NUMBER_WIDTH, RPC_PORT_ID, true)?;
    note("Used from the next start", number_note_x, y, number_note_width)?;
    y += ROW;
    rpc_label("Access token", y)?;
    let status_width = FIELD_WIDTH - TOKEN_BUTTON_WIDTH - GAP;
    child(
        w!("STATIC"),
        token_status(page.saved.rpc_token_set),
        label_style,
        (FIELD_X, y, status_width, CONTROL_HEIGHT),
        TOKEN_STATUS_ID,
    )?;
    button(
        "New token…",
        WINDOW_STYLE(0),
        (FIELD_X + status_width + GAP, y, TOKEN_BUTTON_WIDTH, CONTROL_HEIGHT),
        NEW_TOKEN_ID,
        None,
    )?;
    // Shown in the status line's place when a new token is made, to be
    // copied: it is not shown again once the dialog closes (FR-58).
    let token = child(
        w!("EDIT"),
        "",
        WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_READONLY as u32),
        (FIELD_X, y, status_width, CONTROL_HEIGHT),
        TOKEN_TEXT_ID,
    )?;
    // SAFETY: hides the field just made; a handle, no pointer.
    let _ = unsafe { ShowWindow(token, SW_HIDE) };
    y += ROW + SECTION_GAP;

    section("Appearance", y)?;
    y += 26;
    label("Theme", y)?;
    let labels: Vec<&str> = THEMES.iter().map(|(_, l)| *l).collect();
    let selected = THEMES.iter().position(|(t, _)| *t == form.theme).unwrap_or(0);
    let half = (FIELD_WIDTH - GAP) / 2;
    combo_at(&labels, selected, FIELD_X, y, half, THEME_ID)?;
    button(
        "Window and startup…",
        WINDOW_STYLE(0),
        (FIELD_X + half + GAP, y, half, CONTROL_HEIGHT),
        BEHAVIOUR_ID,
        None,
    )?;
    y += ROW;
    label("Size and speed units", y)?;
    let labels: Vec<&str> = SIZE_UNITS.iter().map(|(_, l)| *l).collect();
    let selected = SIZE_UNITS.iter().position(|(u, _)| *u == form.units.size).unwrap_or(0);
    combo_at(&labels, selected, FIELD_X, y, half, SIZE_UNITS_ID)?;
    let labels: Vec<&str> = SPEED_UNITS.iter().map(|(_, l)| *l).collect();
    let selected = SPEED_UNITS.iter().position(|(u, _)| *u == form.units.speed).unwrap_or(0);
    combo_at(&labels, selected, FIELD_X + half + GAP, y, half, SPEED_UNITS_ID)?;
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
        "Save changes",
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

fn set_text(control: HWND, text: &str) {
    let text = wide(text);
    // SAFETY: `text` is NUL-terminated and alive for the call.
    let _ = unsafe { SetWindowTextW(control, PCWSTR(text.as_ptr())) };
}

fn selection(combo: HWND) -> usize {
    // SAFETY: CB_GETCURSEL takes no pointer.
    let index = unsafe { SendMessageW(combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
    usize::try_from(index).unwrap_or(0)
}

/// The units the two lists have selected.
fn chosen_units(hwnd: HWND) -> Units {
    Units {
        size: SIZE_UNITS
            .get(selection(item(hwnd, SIZE_UNITS_ID)))
            .map_or_else(SizeUnits::default, |(u, _)| *u),
        speed: SPEED_UNITS
            .get(selection(item(hwnd, SPEED_UNITS_ID)))
            .map_or_else(SpeedUnits::default, |(u, _)| *u),
    }
}

/// Show the limit fields in the units just chosen. The limits themselves do
/// not change; a field that cannot be read is left for Save to report.
fn change_units(hwnd: HWND) {
    let new = chosen_units(hwnd);
    let Some((old, (download, upload))) = with_page(hwnd, |page| (page.units, page.limits)) else {
        return;
    };
    let convert = |id, limit| match parse_limit(&text_of(item(hwnd, id)), limit, old) {
        Ok(limit) => {
            set_text(item(hwnd, id), &limit_text(limit, new));
            limit
        }
        Err(_) => limit,
    };
    let limits = (convert(DOWNLOAD_ID, download), convert(UPLOAD_ID, upload));
    set_text(item(hwnd, DOWNLOAD_LABEL_ID), &limit_caption("Download", new));
    set_text(item(hwnd, UPLOAD_LABEL_ID), &limit_caption("Upload", new));
    with_page(hwnd, |page| (page.units, page.limits) = (new, limits));
}

/// Read every field as typed.
fn read_form(hwnd: HWND) -> Form {
    let text = |id| text_of(item(hwnd, id));
    // SAFETY: BM_GETCHECK takes no pointer.
    let rpc_checked =
        unsafe { SendMessageW(item(hwnd, RPC_ENABLED_ID), BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0;
    Form {
        folder: text(FOLDER_ID),
        download: text(DOWNLOAD_ID),
        upload: text(UPLOAD_ID),
        seed_ratio: text(SEED_RATIO_ID),
        seed_hours: text(SEED_HOURS_ID),
        encryption: ENCRYPTIONS
            .get(selection(item(hwnd, ENCRYPTION_ID)))
            .map_or_else(EncryptionMode::default, |(m, _)| *m),
        connections: text(CONNECTIONS_ID),
        listen_port: text(LISTEN_PORT_ID),
        rpc_enabled: rpc_checked == BST_CHECKED.0 as isize,
        rpc_port: text(RPC_PORT_ID),
        theme: THEMES
            .get(selection(item(hwnd, THEME_ID)))
            .map_or_else(ThemeChoice::default, |(t, _)| *t),
        units: chosen_units(hwnd),
        window: with_page(hwnd, |page| page.window).unwrap_or_default(),
        picking: with_page(hwnd, |page| page.picking.clone()).unwrap_or_default(),
        tuning: with_page(hwnd, |page| page.tuning.clone()).unwrap_or_default(),
    }
}

/// Edit the advanced values in their own dialog; they are saved with the
/// rest.
fn change_advanced(hwnd: HWND) {
    let Some(current) = with_page(hwnd, |page| page.tuning.clone()) else {
        return;
    };
    if let Some(tuning) = crate::advanced_dialog::show(hwnd, &current) {
        set_text(item(hwnd, ADVANCED_SUMMARY_ID), &crate::advanced_dialog::summary(&tuning));
        with_page(hwnd, |page| page.tuning = tuning);
    }
    // SAFETY: focuses a control of this thread's dialog by handle.
    let _ = unsafe { SetFocus(item(hwnd, ADVANCED_ID)) };
}

/// Edit the piece-picking settings in their own dialog; they are saved with
/// the rest.
fn change_picking(hwnd: HWND) {
    let Some((current, orders)) = with_page(hwnd, |page| (page.picking.clone(), page.saved.orders.clone())) else {
        return;
    };
    if let Some(picking) = crate::picking_dialog::show(hwnd, &current, &orders) {
        set_text(item(hwnd, PICKING_SUMMARY_ID), &crate::picking_dialog::summary(&picking, &orders));
        with_page(hwnd, |page| page.picking = picking);
    }
    // SAFETY: focuses a control of this thread's dialog by handle.
    let _ = unsafe { SetFocus(item(hwnd, PICKING_ID)) };
}

/// Edit what closing, minimising and signing in to Windows do; saved with
/// the rest.
fn change_behaviour(hwnd: HWND) {
    let Some(current) = with_page(hwnd, |page| (page.window, page.start)) else {
        return;
    };
    if let Some(new) = crate::behaviour_dialog::show(hwnd, current) {
        with_page(hwnd, |page| (page.window, page.start) = new);
    }
    // SAFETY: focuses a control of this thread's dialog by handle.
    let _ = unsafe { SetFocus(item(hwnd, BEHAVIOUR_ID)) };
}

/// Save whether Windows starts Underpass, telling the user if it could not
/// be. An entry that stays on is written again, so it names this executable
/// after a move or an update.
fn save_start(hwnd: HWND) {
    let Some((start, saved)) = with_page(hwnd, |page| (page.start, page.saved_start)) else {
        return;
    };
    if start == saved && start == StartWithWindows::Off {
        return;
    }
    if let Err(e) = crate::startup::apply(start) {
        underpass_log::warn!("could not change starting with Windows: {e}");
        let body = wide(&format!("Starting with Windows could not be changed.\n\n{e}\n\nThe other settings are saved."));
        // SAFETY: `body` is NUL-terminated and outlives the message box; the
        // title is a static `w!` string.
        unsafe { theme::message_box(hwnd, PCWSTR(body.as_ptr()), w!("Settings"), MB_OK | MB_ICONWARNING) };
    }
}

/// Validate and, if every field is right, keep the command and close.
fn save(hwnd: HWND) {
    let form = read_form(hwnd);
    let parsed = with_page(hwnd, |page| {
        let settings = parse_form(&form, page.saved, page.limits)?;
        if settings != *page.saved || page.new_token_hash.is_some() {
            page.result = Some(Command::ApplySettings {
                settings: Box::new(settings),
                rpc_token_hash: page.new_token_hash.take(),
            });
        }
        Ok(())
    });
    match parsed {
        None => {}
        Some(Ok(())) => {
            save_start(hwnd);
            // SAFETY: closes the dialog's own window; no page borrow is held
            // here, and the messages this sends need none.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        Some(Err((input, message))) => {
            let body = wide(&message);
            // SAFETY: `body` is NUL-terminated and outlives the message box;
            // the title is a static `w!` string. EM_SETSEL takes plain
            // offsets.
            unsafe {
                theme::message_box(
                    hwnd,
                    PCWSTR(body.as_ptr()),
                    w!("Settings"),
                    MB_OK | MB_ICONWARNING,
                );
                let field = item(hwnd, input.id());
                let _ = SetFocus(field);
                SendMessageW(field, EM_SETSEL, WPARAM(0), LPARAM(-1));
            }
        }
    }
}

/// Ask the engine for a new RPC token and show it once, to be copied.
fn new_token(hwnd: HWND) {
    let reply = underpass_model::Reply::default();
    let asked = with_page(hwnd, |page| {
        page.commands.send(Command::NewRpcToken { reply: reply.clone() }).is_ok()
    })
    .unwrap_or(false);
    // The engine answers within a pass; the wait only bounds a stuck one.
    let token = if asked { reply.wait(std::time::Duration::from_secs(5)).flatten() } else { None };
    let Some(token) = token else {
        // SAFETY: the body and title are static `w!` strings.
        unsafe {
            theme::message_box(
                hwnd,
                w!("A new token could not be made: the system's random number source failed, or the engine did not answer. The saved token is unchanged."),
                w!("New RPC token"),
                MB_OK | MB_ICONERROR,
            );
        }
        return;
    };
    with_page(hwnd, |page| page.new_token_hash = Some(token.stored_hex));
    // SAFETY: shows and hides the dialog's own controls by handle.
    unsafe {
        let _ = ShowWindow(item(hwnd, TOKEN_STATUS_ID), SW_HIDE);
    }
    let field = item(hwnd, TOKEN_TEXT_ID);
    set_text(field, &token.plaintext);
    // SAFETY: the body and title are static `w!` strings; the other calls
    // take the field's handle and plain values (EM_SETSEL's offsets).
    unsafe {
        let _ = ShowWindow(field, SW_SHOW);
        let _ = SetFocus(field);
        SendMessageW(field, EM_SETSEL, WPARAM(0), LPARAM(-1));
        theme::message_box(
            hwnd,
            w!("Copy the new token now: it is selected in the field beside the button. Only its hash is kept, so it cannot be shown again.\n\nIt replaces the saved token when you save, and is used from the next start."),
            w!("New RPC token"),
            MB_OK | MB_ICONINFORMATION,
        );
        let _ = SetFocus(field);
    }
}

/// Pick the default folder, starting from what the field holds.
fn browse(hwnd: HWND) {
    let field = item(hwnd, FOLDER_ID);
    let current = text_of(field);
    let initial = if current.trim().is_empty() {
        crate::dialog::default_download_dir()
    } else {
        current
    };
    match choose_folder(hwnd, "Default download folder", &initial) {
        DialogResult::Chosen(path) => {
            set_text(field, &path.display().to_string());
            // SAFETY: focuses the dialog's own field by handle.
            let _ = unsafe { SetFocus(field) };
        }
        DialogResult::Failed(reason) => {
            underpass_log::error!("the folder picker failed: {reason}")
        }
        _ => {}
    }
}

/// The settings dialog's window procedure.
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
            // The checkbox asks as a static too, but sits on the dialog.
            let background = if msg == WM_CTLCOLORSTATIC
                && (id < FIRST_INPUT_ID || id == RPC_ENABLED_ID)
            {
                COLOR_BTNFACE
            } else {
                COLOR_WINDOW
            };
            let muted = id == NOTE_ID || id == TOKEN_STATUS_ID;
            theme::control_colors(HDC(w.0 as *mut _), background, muted)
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
            let notification = w.0 >> 16;
            if notification == CBN_SELCHANGE as usize && (id == SIZE_UNITS_ID || id == SPEED_UNITS_ID) {
                change_units(hwnd);
            }
            if notification == BN_CLICKED as usize {
                match id {
                    id if id == IDOK.0 as usize => save(hwnd),
                    id if id == IDCANCEL.0 as usize => {
                        // SAFETY: closes the dialog's own window; no page
                        // borrow is held here.
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    BROWSE_ID => browse(hwnd),
                    NEW_TOKEN_ID => new_token(hwnd),
                    PICKING_ID => change_picking(hwnd),
                    ADVANCED_ID => change_advanced(hwnd),
                    BEHAVIOUR_ID => change_behaviour(hwnd),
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

    /// [`super::parse_form`] for fields still filled from the saved limits.
    fn parse_form(form: &Form, saved: &Settings) -> Result<Settings, (Input, String)> {
        super::parse_form(form, saved, (saved.download_limit, saved.upload_limit))
    }

    fn saved() -> Settings {
        Settings {
            default_download_dir: None,
            download_limit: None,
            upload_limit: Some(1500),
            seeding: SeedDefaults { ratio: Some(1.333), seconds: Some(5000) },
            encryption: EncryptionMode::Preferred,
            listen_port: 6881,
            max_connections: 2048,
            rpc_enabled: false,
            rpc_port: 24680,
            rpc_token_set: true,
            theme: ThemeChoice::System,
            window: WindowBehaviour { close_to_tray: false, minimise_to_tray: true },
            units: Units::default(),
            picking: PickerSettings::default(),
            orders: Vec::new(),
            tuning: Tuning::default(),
        }
    }

    #[test]
    fn native_settings_fields_fit_at_each_scale() {
        let mut settings = saved();
        let folder = format!("D:\\{}Downloads", "long folder\\".repeat(12));
        settings.default_download_dir = Some(folder.clone());
        let commands = std::sync::mpsc::channel::<Command>().0.into();
        for dpi in [96, 120, 144, 192] {
            let (font, section_font) = message_fonts(dpi);
            let mut page = Page {
                saved: &settings, commands: &commands, result: None, new_token_hash: None,
                picking: settings.picking.clone(), tuning: settings.tuning.clone(),
                window: settings.window, start: StartWithWindows::Off, saved_start: StartWithWindows::Off,
                units: settings.units, limits: (settings.download_limit, settings.upload_limit),
                font, section_font, dpi, client_height: 0,
            };
            // SAFETY: the hidden parent owns the test controls. All RECTs
            // are local, and both fonts live until after destruction.
            unsafe {
                let instance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
                let parent = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), None,
                    WS_POPUP, 0, 0, CLIENT_WIDTH * dpi / 96, 800 * dpi / 96,
                    None, None, instance, None).unwrap();
                build(parent, instance.into(), &mut page).unwrap();
                assert_eq!(text_of(item(parent, FOLDER_ID)), folder);
                let bounds = |id| {
                    let mut r = RECT::default();
                    GetWindowRect(item(parent, id), &mut r).unwrap();
                    r
                };
                let browse = bounds(BROWSE_ID);
                for id in [PICKING_ID, ADVANCED_ID, BEHAVIOUR_ID, IDOK.0 as usize, IDCANCEL.0 as usize] {
                    let r = bounds(id);
                    let mut label: Vec<_> = text_of(item(parent, id)).encode_utf16().collect();
                    let dc = GetDC(parent);
                    let old = SelectObject(dc, HGDIOBJ(font.unwrap().0));
                    let mut measured = RECT::default();
                    DrawTextW(dc, &mut label, &mut measured, DT_CALCRECT | DT_SINGLELINE);
                    SelectObject(dc, old);
                    ReleaseDC(parent, dc);
                    let icon = if id == PICKING_ID || id == ADVANCED_ID || id == BEHAVIOUR_ID {
                        assert!((r.right - browse.right).abs() <= 1);
                        0
                    } else { 21 * dpi / 96 };
                    assert!(measured.right + icon < r.right - r.left);
                    assert!(r.bottom <= page.client_height);
                }
                DestroyWindow(parent).unwrap();
                for f in [font, section_font].into_iter().flatten() {
                    let _ = DeleteObject(HGDIOBJ(f.0));
                }
            }
        }
    }

    #[test]
    fn an_untouched_form_gives_back_the_saved_settings() {
        let s = saved();
        assert_eq!(parse_form(&Form::from_settings(&s), &s), Ok(s));
    }

    #[test]
    fn limits_are_kib_and_empty_or_zero_is_none() {
        let s = saved();
        let mut form = Form::from_settings(&s);
        form.download = "512".into();
        form.upload = "0".into();
        let parsed = parse_form(&form, &s).unwrap();
        assert_eq!(parsed.download_limit, Some(512 * 1024));
        assert_eq!(parsed.upload_limit, None);
        form.upload = "".into();
        assert_eq!(parse_form(&form, &s).unwrap().upload_limit, None);
    }

    #[test]
    fn limits_are_read_in_the_chosen_units() {
        let read = |size, speed| parse_limit("800", None, Units { size, speed }).unwrap();
        assert_eq!(read(SizeUnits::Windows, SpeedUnits::SameAsSize), Some(800 * 1024));
        assert_eq!(read(SizeUnits::Binary, SpeedUnits::SameAsSize), Some(800 * 1024));
        assert_eq!(read(SizeUnits::Decimal, SpeedUnits::SameAsSize), Some(800_000));
        assert_eq!(read(SizeUnits::Windows, SpeedUnits::Bits), Some(100_000));
        // An untouched field keeps the exact limit in every unit.
        for size in SizeUnits::ALL {
            for speed in SpeedUnits::ALL {
                let units = Units { size, speed };
                assert_eq!(parse_limit(&limit_text(Some(1500), units), Some(1500), units), Ok(Some(1500)));
            }
        }
    }

    /// Drive the real controls: choosing units relabels and converts the
    /// limit fields, and saving keeps the exact limits.
    #[test]
    fn choosing_units_converts_the_limit_fields() {
        let mut settings = saved();
        settings.download_limit = Some(1024 * 1024);
        let commands = std::sync::mpsc::channel::<Command>().0.into();
        let page = Page {
            saved: &settings, commands: &commands, result: None, new_token_hash: None,
            picking: settings.picking.clone(), tuning: settings.tuning.clone(),
            window: settings.window, start: StartWithWindows::Off, saved_start: StartWithWindows::Off,
            units: settings.units, limits: (settings.download_limit, settings.upload_limit),
            font: None, section_font: None, dpi: 96, client_height: 0,
        };
        // The window is never shown: failing `prepare` ends the dialog.
        let (page, _) = MODAL.run(HWND::default(), page, |hwnd| {
            let choose = |id: usize, index: usize| {
                let command = WPARAM(((CBN_SELCHANGE as usize) << 16) | id);
                // SAFETY: plain values sent to this thread's own dialog.
                unsafe {
                    SendMessageW(item(hwnd, id), CB_SETCURSEL, WPARAM(index), LPARAM(0));
                    SendMessageW(hwnd, WM_COMMAND, command, LPARAM(0));
                }
            };
            let text = |id| text_of(item(hwnd, id));
            assert_eq!((text(DOWNLOAD_ID), text(DOWNLOAD_LABEL_ID)), ("1024".into(), "Download (KB/s)".into()));
            choose(SPEED_UNITS_ID, 1);
            assert_eq!((text(DOWNLOAD_ID), text(DOWNLOAD_LABEL_ID)), ("8388".into(), "Download (kbps)".into()));
            assert_eq!(text(UPLOAD_LABEL_ID), "Upload (kbps)");
            // Typed in kbps, then shown in kB/s.
            set_text(item(hwnd, UPLOAD_ID), "8000");
            choose(SIZE_UNITS_ID, 2);
            choose(SPEED_UNITS_ID, 0);
            assert_eq!((text(UPLOAD_ID), text(UPLOAD_LABEL_ID)), ("1000".into(), "Upload (kB/s)".into()));
            assert_eq!(text(DOWNLOAD_ID), "1048");
            save(hwnd);
            Err(windows::core::Error::empty())
        });
        let Some(Command::ApplySettings { settings: new, .. }) = page.result else {
            panic!("nothing was saved");
        };
        assert_eq!(new.units, Units { size: SizeUnits::Decimal, speed: SpeedUnits::SameAsSize });
        assert_eq!(new.download_limit, Some(1024 * 1024), "not rounded by the changes of unit");
        assert_eq!(new.upload_limit, Some(1_000_000));
    }

    #[test]
    fn bad_fields_name_themselves() {
        let s = saved();
        let wrong = |edit: fn(&mut Form)| {
            let mut form = Form::from_settings(&s);
            edit(&mut form);
            parse_form(&form, &s).unwrap_err().0
        };
        assert_eq!(wrong(|f| f.folder = "relative\\dir".into()), Input::Folder);
        assert_eq!(wrong(|f| f.download = "fast".into()), Input::Download);
        assert_eq!(wrong(|f| f.seed_ratio = "0".into()), Input::SeedRatio);
        assert_eq!(wrong(|f| f.seed_hours = "soon".into()), Input::SeedHours);
        assert_eq!(wrong(|f| f.connections = "0".into()), Input::Connections);
        assert_eq!(wrong(|f| f.listen_port = "70000".into()), Input::ListenPort);
        assert_eq!(wrong(|f| f.rpc_port = "".into()), Input::RpcPort);
        assert_eq!(
            wrong(|f| {
                f.rpc_enabled = true;
                f.rpc_port = "6881".into();
            }),
            Input::RpcPort
        );
    }

    #[test]
    fn a_full_folder_path_is_kept_trimmed() {
        let s = saved();
        let mut form = Form::from_settings(&s);
        form.folder = "  D:\\Downloads ".into();
        assert_eq!(
            parse_form(&form, &s).unwrap().default_download_dir.as_deref(),
            Some("D:\\Downloads")
        );
    }
}
