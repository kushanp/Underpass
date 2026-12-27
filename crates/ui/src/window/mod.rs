//! The native Win32 window (FR-36 to FR-54, C-2).
//!
//! Everything here is a direct `windows` crate call. There is no web view, no
//! UI framework, and no renderer process (C-2, NFR-12). The window is
//! self-drawn: one `WM_PAINT` handler paints the column header, one row per
//! torrent, and a status strip. That is a few hundred lines of Win32 and keeps
//! the whole UI in this process, which is the point of the memory budget.
//!
//! Around the list sit the chrome pieces the spec asks for: the menu bar
//! (FR-40), the action buttons, the tray icon that the window hides into on a
//! close or a minimise (FR-48), and the status strip (FR-41). Every metric
//! is expressed in logical pixels and scaled by the window's DPI, and the font
//! is re-derived when the window changes monitors (FR-46).
//!
//! The window never performs I/O. It reads a [`ViewModel`] snapshot the engine
//! publishes and sends [`Command`]s back through a channel (FR-42, D-10).

#![allow(non_snake_case)]

use crate::file_tree::FileTree;
use crate::icons::{self, Icon};
use crate::details_list::{List, Rows};
use crate::model::{PeerRow, TrackerRow, ViewModel};
use crate::speed_graph::SpeedHistory;
use underpass_core::{EncryptionMode, TorrentPriority};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_WINDOW, GetSysColorBrush,
    InvalidateRect,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, SetFocus,
    VK_CONTROL,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, RedrawWindow, HGDIOBJ, RDW_ALLCHILDREN, RDW_INVALIDATE};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::*;

mod proc;
mod layout;
mod commands;
mod tray;
mod update;
mod menus;
mod open;
mod paint;
mod placement;
mod format;
mod find;
mod removal;

use proc::{wnd_proc, key_down};
use layout::VpnTooltip;
use commands::{sync_ask_dir_check, sync_encryption_check};
use tray::create_tray_menu;
use open::unseen_notices;

/// Command ids for the menu items and the action buttons.
const IDM_FILE_ADD: i32 = 1001;
const IDM_FILE_ADD_MAGNET: i32 = 1002;
const IDM_FILE_EXIT: i32 = 1003;
const IDM_EDIT_START: i32 = 1010;
const IDM_EDIT_PAUSE: i32 = 1011;
const IDM_EDIT_REVERIFY: i32 = 1012;
const IDM_EDIT_REMOVE_KEEP: i32 = 1013;
const IDM_EDIT_REMOVE_DELETE: i32 = 1014;
const IDM_EDIT_SET_LOCATION: i32 = 1015;
const IDM_EDIT_SET_LIMITS: i32 = 1016;
const IDM_EDIT_OPEN_FOLDER: i32 = 1017;
const IDM_EDIT_SELECT_ALL: i32 = 1018;
const IDM_EDIT_TORRENT_PRIORITY: i32 = 1019;
const IDM_EDIT_PRIORITY_NORMAL: i32 = 1021;
const IDM_EDIT_PRIORITY_HIGH: i32 = 1022;
const IDM_EDIT_PRIORITY_LOW: i32 = 1023;
/// The torrent menu's Piece picking submenu and its fixed items; the piece
/// orders follow from `PICK_ORDER_BASE`, one id each.
const IDM_EDIT_PIECE_PICKING: i32 = 1024;
const IDM_PICK_DEFAULT_ORDER: i32 = 1025;
const IDM_PICK_FIRST_LAST: i32 = 1026;
const IDM_PICK_STREAM: i32 = 1027;
const IDM_PICK_SUPER_SEED: i32 = 1028;
const IDM_EDIT_TRACKERS: i32 = 1029;
const PICK_ORDER_BASE: i32 = 7000;
const PICK_ORDER_LIMIT: i32 = 7100;
const TORRENT_PRIORITY_ITEMS: [(i32, TorrentPriority); 3] = [
    (IDM_EDIT_PRIORITY_HIGH, TorrentPriority::High),
    (IDM_EDIT_PRIORITY_NORMAL, TorrentPriority::Normal),
    (IDM_EDIT_PRIORITY_LOW, TorrentPriority::Low),
];
const IDM_FILE_PASTE: i32 = 1004;
const IDM_VIEW_COMPACT: i32 = 1020;
const IDM_PLUGIN_SETTINGS:i32=1041;
const PLUGIN_MENU_BASE:i32=8000;
const IDM_OPTIONS_LOG: i32 = 1040;
const IDM_OPTIONS_DOWNLOAD_DIR: i32 = 1042;
const IDM_OPTIONS_ASK_DIR: i32 = 1043;
const IDM_OPTIONS_ENCRYPT_PREFERRED: i32 = 1044;
const IDM_OPTIONS_ENCRYPT_REQUIRED: i32 = 1045;
const IDM_OPTIONS_ENCRYPT_OFF: i32 = 1046;
const IDM_OPTIONS_SETTINGS: i32 = 1047;
/// Options > Protocol encryption, in menu order.
const ENCRYPTION_ITEMS: [(i32, EncryptionMode, &str); 3] = [
    (IDM_OPTIONS_ENCRYPT_PREFERRED, EncryptionMode::Preferred, "&Preferred"),
    (IDM_OPTIONS_ENCRYPT_REQUIRED, EncryptionMode::Required, "&Required"),
    (IDM_OPTIONS_ENCRYPT_OFF, EncryptionMode::Off, "&Off"),
];
const IDM_HELP_ABOUT: i32 = 1060;
const IDM_HELP_UPDATE: i32 = 1070;
const IDM_HELP_UPDATE_WEEKLY: i32 = 1071;
const IDM_TRAY_SHOW: i32 = 1050;
const IDM_TRAY_PAUSE_ALL: i32 = 1051;
const IDM_TRAY_RESUME_ALL: i32 = 1052;
const IDM_TRAY_EXIT: i32 = 1053;

/// The message the tray icon's clicks arrive on (FR-48), and its icon id.
const WM_TRAY: u32 = WM_APP + 1;
const TRAY_ICON_ID: u32 = 1;
/// Posted to add the queued items (drops, a second launch, the command line)
/// from the message loop.
const WM_OPEN_PENDING: u32 = WM_APP + 2;
/// Posted when the snapshot carries failures not shown yet (FR-50).
const WM_SHOW_NOTICES: u32 = WM_APP + 3;
/// Posted once a start, when the engine's settings have arrived, to warn
/// that no download folder is set.
const WM_CHECK_DOWNLOAD_DIR: u32 = WM_APP + 4;
/// The engine published a snapshot (FR-43).
const WM_SNAPSHOT: u32 = WM_APP + 5;
/// Posted when an update check has an answer to show (FR-71).
const WM_SHOW_UPDATE: u32 = WM_APP + 6;
/// Timer ids: the 4 Hz repaint, and the retry for adds that arrive before the
/// engine's first snapshot.
const TIMER_REPAINT: usize = 1;
const TIMER_OPEN_RETRY: usize = 2;
/// Runs once the window has stopped moving, to save where it is.
const TIMER_PLACEMENT: usize = 3;
/// The WM_COPYDATA tag a second launch uses to hand over what to open ("NYOP").
const COPYDATA_OPEN: usize = 0x4E59_4F50;
/// The main window's class name. A suffix derived from the data folder is
/// added (see [`window_class`]), so a second launch finds the window that owns
/// the same session and nothing else.
const WINDOW_CLASS_BASE: &str = "UnderpassWindow";

/// The window class for a session: the base name plus a short hash of the
/// data folder, compared case-insensitively as Windows paths are. Two copies
/// with different data folders have different sessions, so they may both run;
/// two with the same folder may not.
pub fn window_class(data_dir: &str) -> String {
    // FNV-1a: stable across runs and builds, which a std hasher is not.
    let mut hash: u32 = 0x811c_9dc5;
    for b in data_dir.trim_end_matches(['/', '\\']).to_lowercase().bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{WINDOW_CLASS_BASE}-{hash:08x}")
}

/// Button control ids.
const BTN_ADD: i32 = 3001;
const BTN_MAGNET: i32 = 3002;
const BTN_START: i32 = 3003;
const BTN_PAUSE: i32 = 3004;
const BTN_VERIFY: i32 = 3005;
const BTN_REMOVE: i32 = 3006;
/// The status strip, drawn rather than a real status control.
const ID_STATUS: i32 = 3100;
/// The support figure at the status strip's right end: the thread count,
/// which NFR-13 requires in the status bar.
const ID_STATUS_SUPPORT: i32 = 3101;
/// The VPN indicator, between the transfer figures and the thread count.
/// It is empty and has no width unless torrent traffic runs through a tunnel.
const ID_STATUS_VPN: i32 = 3102;
const ID_DETAILS_TABS: i32 = 3103;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailsTab {
    PieceGraph,
    TorrentContents,
    Peers,
    Trackers,
}

const DETAILS_TABS: [(DetailsTab, &str, Icon); 4] = [
    (DetailsTab::PieceGraph, "Piece Graph", icons::CHART_NO_AXES_COLUMN),
    (DetailsTab::TorrentContents, "Torrent Contents", icons::LIST_TREE),
    (DetailsTab::Peers, "Peers", icons::USERS),
    (DetailsTab::Trackers, "Trackers", icons::RADIO),
];

/// The window's persistent state, owned by the message loop.
struct AppState {
    /// The most recent snapshot from the engine (FR-42).
    model: ViewModel,
    view: find::View,
    speed_history: SpeedHistory,
    /// Currently selected torrent ids (FR-38).
    selected: Vec<i64>,
    /// Row under the cursor, for hover.
    hover: Option<i64>,
    /// Index of the first row shown, when there are more rows than fit.
    scroll: usize,
    details_tab: DetailsTab,
    file_tree: FileTree,
    file_tree_drag_offset: Option<i32>,
    shown_peers: Rows<PeerRow>,
    shown_trackers: Rows<TrackerRow>,
    /// The row a shift-click selects from (FR-38).
    anchor: Option<i64>,
    /// Items waiting to be added: dropped files, a second launch's arguments,
    /// or this launch's command line.
    pending_open: Vec<String>,
    /// True while an add is prompting, so queued items wait their turn.
    opening: bool,
    /// The newest failure notice already shown (FR-50).
    notice_seen: u64,
    /// The newest update answer already shown (FR-71).
    update_seen: u64,
    /// True while the failure dialog is open, so a second one does not stack
    /// on top of it.
    showing_notices: bool,
    /// True once this start has checked that a download folder is set.
    download_dir_checked: bool,
    /// The status text last given to the status strip, so it is only reset
    /// (and repainted) when it changes.
    status_text: String,
    /// The same, for the thread count at the strip's right end.
    support_text: String,
    /// The same, for the VPN indicator.
    vpn_text: String,
    vpn_tooltip: Option<VpnTooltip>,
    /// Compact mode hides rates and columns (FR-45).
    compact: bool,
    /// Where the window is, as last stored for the next start (FR-55).
    placement: Option<underpass_model::WindowPlacement>,
    /// The window was maximised last time and has not been shown yet.
    show_maximised: bool,
    /// Commands to the engine.
    tx: underpass_model::CommandSender,
    /// The engine's latest snapshot, taken on `WM_SNAPSHOT`.
    snapshots: underpass_model::snapshot::SnapshotReader,
    /// True once the user asked to exit, so closing hides instead (FR-48).
    exiting: bool,
    /// The message font for the window's current DPI, so text stays crisp when
    /// the window moves between monitors (FR-46). Replaced on a DPI change.
    font: Option<windows::Win32::Graphics::Gdi::HFONT>,
    /// The tray icon's context menu, built once (FR-48).
    tray_menu: Option<HMENU>,
    /// True when the shell accepted the tray icon. Without it a hidden window
    /// could not be brought back, so closing minimises instead (FR-48).
    tray: bool,
    /// The tray icon's tooltip as last given to the shell, and when, so it is
    /// refreshed at most once a second and only when it changes.
    tray_tip: String,
    tray_tip_at: std::time::Instant,
}

/// Control and layout metrics in logical pixels, scaled by the window's DPI so
/// the window keeps its proportions at 125%, 150% and 200% (FR-46).
const BUTTON_WIDTH: i32 = 96;
const BUTTON_HEIGHT: i32 = 28;
const BUTTON_PITCH: i32 = 100;
const TOOLBAR_HEIGHT: i32 = 40;
const TOOLBAR_GROUP_GAP: i32 = 8;
const TOOLBAR_BUTTONS: [(i32, &str, Icon); 6] = [
    (BTN_ADD, "Add file", icons::PLUS),
    (BTN_MAGNET, "Add link", icons::LINK_2),
    (BTN_START, "Start", icons::PLAY),
    (BTN_PAUSE, "Pause", icons::PAUSE),
    (BTN_VERIFY, "Verify", icons::CHECK_CHECK),
    (BTN_REMOVE, "Remove from list", icons::LIST_MINUS),
];
const STATUS_HEIGHT: i32 = 22;
const DETAILS_HEIGHT: i32 = 246;
const MIN_DETAILS_HEIGHT: i32 = 166;
const DETAILS_TAB_HEIGHT: i32 = 30;
const MIN_SPEED_GRAPH_HEIGHT: i32 = 54;
const DETAILS_TAB_WIDTH: i32 = 134;
/// The width of the thread count at the status strip's right end.
const STATUS_SUPPORT_WIDTH: i32 = 90;
/// The width of the VPN indicator, enough for "VPN connected (100.100.100.100)".
const STATUS_VPN_WIDTH: i32 = 250;
/// The VPN indicator's text colours: green when the tunnel is ready, red while the
/// kill switch holds it.
const VPN_UP: windows::Win32::Foundation::COLORREF = rgb(0, 128, 0);
const VPN_DOWN: windows::Win32::Foundation::COLORREF = rgb(196, 43, 28);
const EDGE_PAD: i32 = 6;
const DEFAULT_WIDTH: i32 = 920;
/// The default client height.
///
/// Tall enough that the piece map and file tree fit below the torrent list
/// without the window having to be enlarged by hand (FR-53).
const DEFAULT_HEIGHT: i32 = 700;
const MIN_WIDTH: i32 = 800;
const MIN_HEIGHT: i32 = 360;

/// Run the UI thread: create the window and pump messages until exit.
///
/// `snapshot_rx` delivers view models; `cmd_tx` sends user actions back. This
/// is the only place the window and the engine meet, and it meets them through
/// two channels rather than shared state (FR-42). `open` is what the command
/// line asked to add; the window adds it once it is up. `hidden` starts it in
/// the notification area. `placement` is where the window was last time.
pub fn run(
    snapshots: underpass_model::snapshot::SnapshotReader,
    cmd_tx: impl Into<underpass_model::CommandSender>,
    open: Vec<String>,
    data_dir: &str,
    hidden: bool,
    placement: Option<underpass_model::WindowPlacement>,
) -> std::io::Result<()> {
    // Per-monitor DPI awareness, so text is crisp at 125/150/200% (FR-46).
    // SAFETY: a process-level setting, applied before any window exists.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // SAFETY: with no module name there is no string to read; the call
    // returns the executable's own handle.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| std::io::Error::other(e.to_string()))?;

    let state = Box::new(AppState {
        model: ViewModel::default(),
        view: find::View::default(),
        speed_history: SpeedHistory::default(),
        selected: Vec::new(),
        hover: None,
        scroll: 0,
        details_tab: DetailsTab::PieceGraph,
        file_tree: FileTree::default(),
        file_tree_drag_offset: None,
        shown_peers: Rows::default(),
        shown_trackers: Rows::default(),
        anchor: None,
        pending_open: open,
        opening: false,
        notice_seen: 0,
        update_seen: 0,
        showing_notices: false,
        download_dir_checked: false,
        status_text: String::new(),
        support_text: String::new(),
        vpn_text: String::new(),
        vpn_tooltip: None,
        compact: false,
        placement: None,
        show_maximised: false,
        tx: cmd_tx.into(),
        snapshots,
        exiting: false,
        font: None,
        tray_menu: create_tray_menu(),
        tray: false,
        tray_tip: "Underpass".to_string(),
        tray_tip_at: std::time::Instant::now(),
    });
    // The state outlives the window, so a raw pointer into the wnd_proc is
    // sound: it is reclaimed after the message loop returns.
    let state_ptr = Box::into_raw(state);

    let class_wide = to_wide(&window_class(data_dir));
    let class_name = PCWSTR(class_wide.as_ptr());
    // SAFETY: registering a window class from a fully initialised WNDCLASSW.
    // `class_name` points into `class_wide`, a NUL-terminated buffer that
    // lives to the end of `run`, past the window's lifetime; `wnd_proc` has
    // the window-procedure signature; resource 101 is an integer resource
    // id, not a string pointer.
    unsafe {
        let wc = WNDCLASSW {
            // CS_DBLCLKS delivers double-clicks, which open a torrent's folder.
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance.into(),
            // Resource 101 is the application icon in the executable's app.rc.
            hIcon: LoadIconW(instance, PCWSTR(101 as *const u16)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);
    }

    // The default size is a logical one, so the window opens at the same
    // apparent size whatever the display scaling (FR-46).
    // SAFETY: a parameterless query.
    let start_dpi = unsafe { GetDpiForSystem().max(96) as i32 };
    // Created where it was, not moved there: a move to a screen with other
    // scaling would resize it.
    let (x, y, width, height) = placement.as_ref().and_then(placement::restored).unwrap_or((
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        scale(DEFAULT_WIDTH, start_dpi),
        scale(DEFAULT_HEIGHT, start_dpi),
    ));

    // SAFETY: a plain overlapped window of the class registered above.
    // lpCreateParams carries `state_ptr`, a live Box allocation that
    // WM_CREATE stores on the window and that is freed only after the
    // message loop ends (or just below, if creation fails).
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("Underpass"),
            WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0),
            x,
            y,
            width,
            height,
            HWND(std::ptr::null_mut()),
            HMENU(std::ptr::null_mut()),
            instance,
            Some(state_ptr as *const core::ffi::c_void),
        )
    };
    let hwnd = match hwnd {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: `state_ptr` came from Box::into_raw above and no window
            // exists to hold it, so this is its only owner.
            unsafe { drop(Box::from_raw(state_ptr)) };
            underpass_log::error!("CreateWindowExW failed: {e}");
            return Err(std::io::Error::other(e.to_string()));
        }
    };
    underpass_log::info!("window created");

    // `CreateWindowExW` leaves the window hidden unless the style says
    // otherwise, so it is shown and brought to the front here. One started
    // hidden stays so, with its tray icon as the way in; without an icon it
    // starts minimised on the taskbar.
    // SAFETY: ShowWindow and PostMessageW take our window by handle. The
    // state is read through `st` from state_of under St's invariant; the
    // borrow ends inside the closure, before the post.
    unsafe {
        let tray = state_of(hwnd).is_some_and(|st| (*st.0).tray);
        if let Some(st) = state_of(hwnd) {
            (*st.0).show_maximised = placement.is_some_and(|p| p.maximised);
            (*st.0).placement = placement::current(hwnd, st);
        }
        if !hidden {
            tray::show_window(hwnd);
        } else if !tray {
            let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        }
        // Anything the command line named is added once the loop is running.
        if state_of(hwnd).is_some_and(|st| !(*st.0).pending_open.is_empty()) {
            let _ = PostMessageW(hwnd, WM_OPEN_PENDING, WPARAM(0), LPARAM(0));
        }
    }
    underpass_log::info!("window {}", if hidden { "started in the notification area" } else { "shown" });

    // Each snapshot the engine publishes into an empty slot posts one
    // message; the window takes the newest when it handles it.
    let target = hwnd.0 as isize;
    let post = move || {
        // SAFETY: a parameterless post, by handle; posting to a window that
        // may be gone fails harmlessly.
        let _ = unsafe { PostMessageW(HWND(target as *mut _), WM_SNAPSHOT, WPARAM(0), LPARAM(0)) };
    };
    if let Some(st) = state_of(hwnd) {
        // SAFETY: St's invariant: the state lives until after the loop below
        // ends, and on_publish sends no window message.
        unsafe { (*st.0).snapshots.on_publish(post) };
    }

    let result = message_loop(hwnd);
    underpass_log::info!("message loop ended");

    // SAFETY: the loop ends after WM_DESTROY, so no window procedure can use
    // `state_ptr` any more and this is the Box's only owner. The font and the
    // tray menu are ours to release: the font is not a stock object, and the
    // menu is not attached to the window.
    unsafe {
        let state = &mut *state_ptr;
        if let Some(font) = state.font.take() {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
        if let Some(menu) = state.tray_menu.take() {
            let _ = DestroyMenu(menu);
        }
        drop(Box::from_raw(state_ptr));
    }
    result
}

/// Scale a logical pixel metric for a DPI (FR-46).
fn scale(value: i32, dpi: i32) -> i32 {
    value * dpi / 96
}

/// The window's DPI, never below the 96 baseline (FR-46).
fn dpi_of(hwnd: HWND) -> i32 {
    // SAFETY: GetDpiForWindow is a query with no failure mode; zero means the
    // window is not yet associated with a display.
    unsafe { GetDpiForWindow(hwnd).max(96) as i32 }
}

/// Take the newest snapshot the engine published and show it (FR-43). The
/// engine posts `WM_SNAPSHOT` when one arrives, and a modal dialog's loop
/// dispatches it too, so the list keeps updating behind a dialog.
fn apply_snapshot(hwnd: HWND) {
    let Some(st) = state_of(hwnd) else {
        return;
    };
    // SAFETY: take ownership before synchronising native controls.
    let Some(model) = (unsafe { (*st.0).snapshots.take() }) else {
        return;
    };
    // The units chosen in Settings, set before anything formats the snapshot.
    let units_changed = model.settings.as_ref().is_some_and(|s| underpass_model::units::set_current(s.units));
    paint::update_snapshot(hwnd, st, model);
    if units_changed {
        // Rows whose values did not change still show the old units.
        // SAFETY: schedules a repaint of our own window and its children; it
        // sends no message, and a stale handle makes it fail.
        let _ = unsafe { RedrawWindow(hwnd, None, None, RDW_INVALIDATE | RDW_ALLCHILDREN) };
    }
    sync_ask_dir_check(hwnd, st);
    sync_encryption_check(hwnd, st);
    // The theme chosen in Settings: repaint as a Windows
    // theme change would.
    // SAFETY: a copy out of the state under St's invariant; the borrow ends
    // with the statement.
    let theme = unsafe { (*st.0).model.settings.as_ref().map(|s| s.theme) };
    if theme.is_some_and(crate::theme::set_theme_choice) {
        // SAFETY: a parameterless message to our own window; no reference
        // into the state is alive across it.
        unsafe { SendMessageW(hwnd, WM_THEMECHANGED, WPARAM(0), LPARAM(0)) };
    }
    // Behind a modal dialog (the window is disabled) the list updates, but
    // the notices and the folder check wait for a snapshot after it closes,
    // rather than opening on top of it.
    // SAFETY: a query on our own window; a stale handle reads as disabled.
    if !unsafe { IsWindowEnabled(hwnd) }.as_bool() {
        return;
    }
    // A failure the user has not seen yet is shown from its own
    // message, so taking a snapshot is never held up by a dialog (FR-50).
    // SAFETY: reads under St's invariant; the borrows end with the block.
    let pending = unsafe {
        !(*st.0).showing_notices
            && !unseen_notices(&(*st.0).model.notices, (*st.0).notice_seen).is_empty()
    };
    if pending {
        // SAFETY: posting a parameterless message to our own window; a stale
        // handle makes it fail.
        let _ = unsafe { PostMessageW(hwnd, WM_SHOW_NOTICES, WPARAM(0), LPARAM(0)) };
    }
    update::post_unseen(hwnd, st);
    // Once the saved settings are known, the window is on screen, and no add
    // or failure dialog is open, check the download folder.
    // SAFETY: reads under St's invariant; the borrows end with the block.
    let check = unsafe {
        !(*st.0).download_dir_checked
            && tray::window_shown(hwnd)
            && (*st.0).model.settings.is_some()
            && !(*st.0).opening
            && (*st.0).pending_open.is_empty()
            && !(*st.0).showing_notices
    };
    if check {
        // SAFETY: a field write under St's invariant, then a parameterless
        // post to our own window, which does not run the window procedure
        // here.
        unsafe {
            (*st.0).download_dir_checked = true;
            let _ = PostMessageW(hwnd, WM_CHECK_DOWNLOAD_DIR, WPARAM(0), LPARAM(0));
        }
    }
}

/// Pump messages until the window closes. Snapshots arrive as
/// `WM_SNAPSHOT` (FR-43).
fn message_loop(hwnd: HWND) -> std::io::Result<()> {
    // 4 Hz redraw, the rate the spec fixes (FR-43).
    // SAFETY: a timer on our own window with no callback; a stale handle
    // makes it fail.
    unsafe { SetTimer(hwnd, TIMER_REPAINT, 250, None) };

    // SAFETY: MSG is plain data (integers, handles and a POINT), for which
    // all zero bits is a valid value.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: GetMessageW fills `msg`, a live MSG on this stack. The rest
        // forwards that message, exactly as the system queued it, to windows
        // of this thread; the Tab redirect only messages our own window and
        // its tab control, and a stale handle makes those calls fail.
        unsafe {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r == BOOL(0) {
                break;
            }
            if msg.message == WM_KEYDOWN && find::key(hwnd, &msg) { continue; }
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x09
                && List::ALL.iter().any(|kind| kind.control(hwnd) == Some(msg.hwnd))
            {
                if key_down(VK_CONTROL) {
                    SendMessageW(hwnd, msg.message, msg.wParam, msg.lParam);
                } else if let Ok(tabs) = GetDlgItem(hwnd, ID_DETAILS_TABS) {
                    let _ = SetFocus(tabs);
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// The window's state, as [`state_of`] finds it on the window: the box
/// [`run`] creates, which outlives the window and is reclaimed only after
/// the message loop ends. Only `state_of` makes one (the field is private to
/// this module), so a function given one can read and write the state
/// without asking its caller for anything. Everything runs on the one UI
/// thread; what keeps the accesses apart is that none of them holds a
/// reference into the state across a call that can re-enter the window
/// procedure.
#[derive(Clone, Copy)]
struct St(*mut AppState);

/// The state stored on the window.
///
/// Only a window of the main window's class (`window_class`) counts: other
/// windows, dialogs and controls, keep other things in their user data.
fn state_of(hwnd: HWND) -> Option<St> {
    let mut name = [0u16; 64];
    // SAFETY: reads the window's class name into a local buffer, and fails
    // harmlessly for a stale handle.
    let len = usize::try_from(unsafe { GetClassNameW(hwnd, &mut name) }).ok()?;
    if !String::from_utf16_lossy(&name[..len]).starts_with(WINDOW_CLASS_BASE) {
        return None;
    }
    // SAFETY: reading a window's user data reads none of our memory; a stale
    // handle returns 0. The window is the main window, whose user data is the
    // pointer WM_CREATE stored there, from the box `run` keeps alive until
    // after the message loop ends, so the St made from it meets St's
    // invariant.
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppState;
    if p.is_null() {
        None
    } else {
        Some(St(p))
    }
}

/// Show an error that stops the program before its window opens.
pub fn show_startup_error(message: &str) {
    message_box(HWND::default(), "Underpass", message)
}

/// Hand what this launch was asked to open to a window that is already
/// running, and bring that window forward unless `show` is false and there is
/// nothing to open.
///
/// Returns true when a running window took it, or exists but is not
/// answering, so the caller must not start a second engine on the same
/// session. False means no window is running and this launch should start.
pub fn forward_to_running(data_dir: &str, items: &[String], show: bool) -> bool {
    let class = to_wide(&window_class(data_dir));
    // SAFETY: plain window lookups and one WM_COPYDATA send; the payload
    // outlives the synchronous send.
    unsafe {
        let Ok(hwnd) = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) else {
            return false;
        };
        if hwnd.is_invalid() {
            return false;
        }
        if !show && items.is_empty() {
            return true;
        }
        // This launch came from the user, so it may hand the foreground to
        // the running window.
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let payload: Vec<u16> = items.join("\n").encode_utf16().collect();
        let data = COPYDATASTRUCT {
            dwData: COPYDATA_OPEN,
            cbData: (payload.len() * 2) as u32,
            lpData: payload.as_ptr() as *mut _,
        };
        let mut answer = 0usize;
        let sent = SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&data as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG,
            5000,
            Some(&mut answer),
        );
        if sent.0 == 0 || answer == 0 {
            crate::theme::message_box(
                HWND::default(),
                w!("Underpass is already running but is not responding."),
                w!("Underpass"),
                MB_OK | MB_ICONWARNING,
            );
        }
        true
    }
}

/// Pack an RGB triple into the `COLORREF` GDI expects (0x00BBGGRR).
const fn rgb(r: u8, g: u8, b: u8) -> windows::Win32::Foundation::COLORREF {
    windows::Win32::Foundation::COLORREF(
        (r as u32) | ((g as u32) << 8) | ((b as u32) << 16),
    )
}

/// Widen a string for a Win32 `*w` call.
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A NUL-terminated UTF-16 string, for the dialog helpers.
fn wide(s: &str) -> Vec<u16> {
    to_wide(s)
}

/// Show a modal error box (FR-50).
fn message_box(owner: HWND, title: &str, body: &str) {
    // SAFETY: both strings are NUL-terminated temporaries from `wide`, which
    // live until the end of this statement, after the modal box has closed.
    let _ = unsafe { crate::theme::message_box(owner, PCWSTR(wide(body).as_ptr()), PCWSTR(wide(title).as_ptr()), MB_OK | MB_ICONERROR) };
}

/// Show a modal information box.
fn notify_box(owner: HWND, title: &str, body: &str) {
    // SAFETY: both strings are NUL-terminated temporaries from `wide`, which
    // live until the end of this statement, after the modal box has closed.
    let _ = unsafe {
        crate::theme::message_box(
            owner,
            PCWSTR(wide(body).as_ptr()),
            PCWSTR(wide(title).as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::format::{about_text, format_status, format_threads, format_vpn, format_vpn_tooltip, row_cells, tray_tip};
    use super::layout::{
        clamp_scroll, column_widths, create_controls, details_bounds, details_content, next_selection, row_at,
        rows_that_fit, rows_top, scroll_to_show, COLUMNS, COMPACT_COLUMNS, HEADER_H, ROW_H,
    };
    use super::open::notice_text;
    use super::paint::FileTreeViewport;
    use super::tray::tray_can_pause_resume;
    use crate::model::{Command, Notice, StatusBar, TorrentRow, UiState, VpnKind};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HINSTANCE, LRESULT, POINT, RECT};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};

    pub(super) fn sample(id: i64, name: &str, state: UiState) -> TorrentRow {
        TorrentRow {
            priority: TorrentPriority::Normal,
            id,
            name: name.to_string(),
            state,
            fraction: 0.5,
            downloaded: 100,
            uploaded: 50,
            download_rate: 1024,
            upload_rate: 512,
            connected_peers: 3,
            known_peers: 8,
            banned_peers: 0,
            peers: std::sync::Arc::from([]),
            trackers: std::sync::Arc::from([]),
            reason: None,
            total_length: 200,
            piece_count: 4,
            completed_pieces: 2,
            download_dir: "C:/d".into(),
            files: std::sync::Arc::from(Vec::<String>::new()),
            file_sizes: std::sync::Arc::from(Vec::<u64>::new()),
            file_progress: std::sync::Arc::from(Vec::<u32>::new()),
            file_priorities: std::sync::Arc::from([]),
            seeding: Default::default(),
            download_limit: None,
            upload_limit: None,
            unreconcilable: false,
            piece_states: std::sync::Arc::from(vec![true, true, false, false]),
            active_pieces: std::sync::Arc::from(Vec::<u32>::new()),
            active_progress: std::sync::Arc::from(Vec::<(u32, u32)>::new()),
        }
    }

    pub(super) fn state_with(rows: Vec<TorrentRow>) -> AppState {
        AppState {
            view: find::View::with_rows(rows.len()),
            model: ViewModel {
                torrents: rows,
                revision: 1,
                ..Default::default()
            },
            speed_history: SpeedHistory::default(),
            selected: Vec::new(),
            hover: None,
            scroll: 0,
            details_tab: DetailsTab::PieceGraph,
            file_tree: FileTree::default(),
            file_tree_drag_offset: None,
            shown_peers: Rows::default(),
            shown_trackers: Rows::default(),
            anchor: None,
            pending_open: Vec::new(),
            opening: false,
            notice_seen: 0,
            update_seen: 0,
            showing_notices: false,
            download_dir_checked: false,
            status_text: String::new(),
            support_text: String::new(),
            vpn_text: String::new(),
            vpn_tooltip: None,
            compact: false,
            placement: None,
            show_maximised: false,
            tx: std::sync::mpsc::channel::<Command>().0.into(),
            snapshots: underpass_model::snapshot::snapshot_slot().1,
            exiting: false,
            font: None,
            tray_menu: None,
            tray: false,
            tray_tip: String::new(),
            tray_tip_at: std::time::Instant::now(),
        }
    }

    #[test]
    fn the_tray_tooltip_reports_rates_and_counts() {
        let mut st = state_with(vec![
            sample(1, "a", UiState::Downloading),
            sample(2, "b", UiState::Downloading),
            sample(3, "c", UiState::Seeding),
            sample(4, "d", UiState::Queued),
        ]);
        st.model.status.download_rate = 2 * 1024 * 1024;
        let tip = tray_tip(&st.model);
        assert_eq!(tip, "Underpass\n\u{2193} 2.0 MB/s  \u{2191} 0 B/s\n2 downloading, 1 seeding");
        // The shell's tooltip holds 127 characters.
        assert!(tip.encode_utf16().count() < 128);
        assert_eq!(tray_tip(&state_with(Vec::new()).model).lines().count(), 2);
    }

    #[test]
    fn the_tray_menu_greys_what_would_do_nothing() {
        assert_eq!(tray_can_pause_resume(&state_with(Vec::new()).model), (false, false));
        let paused = state_with(vec![sample(1, "a", UiState::Paused)]);
        assert_eq!(tray_can_pause_resume(&paused.model), (false, true));
        let mixed = state_with(vec![
            sample(1, "a", UiState::Paused),
            sample(2, "b", UiState::Seeding),
        ]);
        assert_eq!(tray_can_pause_resume(&mixed.model), (true, true));
    }

    #[test]
    fn a_row_shows_every_specified_column() {
        let row = sample(1, "ubuntu.iso", UiState::Downloading);
        let cells = row_cells(&row, false);
        assert_eq!(cells.len(), COLUMNS.len(), "one cell per column");
        for expected in ["ubuntu.iso", "downloading", "200 B", "50.0%", "1.0 KB/s", "512 B/s", "3/8"] {
            assert!(cells.iter().any(|c| c == expected), "missing {expected}: {cells:?}");
        }
    }

    #[test]
    fn the_contents_tab_uses_its_full_page_and_scrolls_to_the_last_file() {
        let mut row = sample(1, "Nested", UiState::Downloading);
        row.files = (1..=25).map(|i| format!("folder/file-{i}.bin")).collect::<Vec<_>>().into();
        let dpi = 144;
        let client = RECT { right: 1100, bottom: 500, ..RECT::default() };
        let pane = details_bounds(client, dpi);
        let content = details_content(pane, dpi);
        let view = FileTreeViewport::new(content, dpi, false).unwrap();
        assert_eq!(pane.bottom, client.bottom - scale(STATUS_HEIGHT, dpi));
        assert_eq!(view.header_top, content.top);
        assert!(view.rows >= 3);
        assert!(view.bottom() <= pane.bottom);

        let mut tree = FileTree::default();
        tree.sync(&row.files);
        let scrollbar = view.scrollbar(&tree, dpi).unwrap();
        let drag_offset = view.click(&mut tree, POINT { x: view.track_left, y: scrollbar.thumb.top + 2 }, dpi, false, false);
        assert_eq!(drag_offset, Some(2));
        tree.scroll = scrollbar.scroll_at(view.bottom() - drag_offset.unwrap());
        assert_eq!(tree.entry(tree.scroll + view.rows - 1).unwrap().file, Some(24));
        view.click(&mut tree, POINT { x: view.track_left, y: view.rows_top() }, dpi, false, false);
        view.click(&mut tree, POINT { x: view.left, y: view.rows_top() }, dpi, false, false);
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn compact_mode_shows_name_state_and_progress() {
        let mut row = sample(1, "x", UiState::Seeding);
        row.fraction = 1.0;
        let cells = row_cells(&row, true);
        assert_eq!(cells.len(), COMPACT_COLUMNS.len());
        assert!(cells.iter().any(|c| c == "100.0%"));
        assert_eq!(cells[1], "seeding");
        row.state = UiState::Paused;
        row.reason = Some("stopped by user".into());
        assert_eq!(row_cells(&row, true)[1], "paused");
        assert!(!cells.iter().any(|c| c == "3/8"), "peers hidden: {cells:?}");
        assert!(!cells.iter().any(|c| c == "1.0 KB/s"), "rates hidden: {cells:?}");
    }

    #[test]
    fn every_column_has_a_header_and_a_width() {
        for column in COLUMNS.iter().chain(COMPACT_COLUMNS.iter()) {
            assert!(!column.header.is_empty());
            assert!(column.width > 0);
        }
        // The columns, at their minimum widths, fit the list area of a window
        // at the minimum width.
        let total: i32 = COLUMNS.iter().map(|c| c.width).sum();
        assert!(total <= MIN_WIDTH - 2 * EDGE_PAD, "columns fit the minimum window: {total}");
        // Exactly one column stretches in each layout.
        assert_eq!(COLUMNS.iter().filter(|c| c.flex).count(), 1);
        assert_eq!(COMPACT_COLUMNS.iter().filter(|c| c.flex).count(), 1);
    }

    #[test]
    fn a_click_maps_to_the_right_row() {
        let st = state_with(vec![
            sample(1, "a", UiState::Downloading),
            sample(2, "b", UiState::Downloading),
        ]);
        // Above the header is no row.
        assert_eq!(row_at(&st, 5, HEADER_H, ROW_H, 20), None);
        // First row, second row, and past the end.
        assert_eq!(row_at(&st, HEADER_H + 2, HEADER_H, ROW_H, 20), Some(1));
        assert_eq!(row_at(&st, HEADER_H + ROW_H + 2, HEADER_H, ROW_H, 20), Some(2));
        assert_eq!(row_at(&st, HEADER_H + 10 * ROW_H, HEADER_H, ROW_H, 20), None);
    }

    #[test]
    fn the_window_class_is_per_data_folder() {
        let a = window_class(r"C:\Users\u\AppData\Local\Underpass");
        // Case and a trailing separator do not make a different session.
        assert_eq!(a, window_class(r"c:\users\U\appdata\local\Underpass\"));
        assert_ne!(a, window_class(r"D:\scratch\Underpass"));
        assert!(a.starts_with("UnderpassWindow-"));
        assert_eq!(a.len(), "UnderpassWindow-".len() + 8);
    }

    #[test]
    fn notices_are_shown_once_and_batched() {
        let notices = vec![
            Notice { seq: 1, message: "first".into() },
            Notice { seq: 2, message: "second".into() },
            Notice { seq: 3, message: "third".into() },
        ];
        assert_eq!(unseen_notices(&notices, 0).len(), 3);
        assert!(unseen_notices(&notices, 3).is_empty());
        let fresh = unseen_notices(&notices, 2);
        assert_eq!(notice_text(&fresh), "third");
        let text = notice_text(&unseen_notices(&notices, 1));
        assert!(text.starts_with("2 actions failed:"), "{text}");
        assert!(text.contains("- second") && text.contains("- third"), "{text}");
    }

    #[test]
    fn a_click_counts_from_the_scroll_position() {
        let mut st = state_with((1..=10).map(|i| sample(i, "t", UiState::Downloading)).collect());
        st.scroll = 4;
        // The first row on screen is the fifth torrent.
        assert_eq!(row_at(&st, HEADER_H + 2, HEADER_H, ROW_H, 3), Some(5));
        assert_eq!(row_at(&st, HEADER_H + 2 * ROW_H + 2, HEADER_H, ROW_H, 3), Some(7));
        // Below the last whole row shown is not a row, even though more exist.
        assert_eq!(row_at(&st, HEADER_H + 3 * ROW_H + 2, HEADER_H, ROW_H, 3), None);
    }

    #[test]
    fn scrolling_stays_in_range_and_follows_the_selection() {
        assert_eq!(rows_that_fit(22 + 5 * 20 + 7, 22, 20), 5);
        assert_eq!(rows_that_fit(10, 22, 20), 0);
        // Ten rows, four visible: the top can go no further than row six.
        assert_eq!(clamp_scroll(9, 10, 4), 6);
        assert_eq!(clamp_scroll(3, 10, 4), 3);
        assert_eq!(clamp_scroll(3, 2, 4), 0);
        // Selecting below the view scrolls just enough; above it, to it.
        assert_eq!(scroll_to_show(0, 5, 4), 2);
        assert_eq!(scroll_to_show(4, 1, 4), 1);
        assert_eq!(scroll_to_show(2, 3, 4), 2);
    }

    #[test]
    fn navigation_keys_move_the_selection() {
        const UP: u32 = 0x26;
        const DOWN: u32 = 0x28;
        const PG_UP: u32 = 0x21;
        const PG_DOWN: u32 = 0x22;
        const HOME: u32 = 0x24;
        const END: u32 = 0x23;
        // Nothing selected: Down starts at the top, Up at the bottom.
        assert_eq!(next_selection(None, DOWN, 10, 4), 0);
        assert_eq!(next_selection(None, UP, 10, 4), 9);
        assert_eq!(next_selection(Some(3), DOWN, 10, 4), 4);
        assert_eq!(next_selection(Some(9), DOWN, 10, 4), 9);
        assert_eq!(next_selection(Some(0), UP, 10, 4), 0);
        assert_eq!(next_selection(Some(1), PG_DOWN, 10, 4), 5);
        assert_eq!(next_selection(Some(8), PG_DOWN, 10, 4), 9);
        assert_eq!(next_selection(Some(2), PG_UP, 10, 4), 0);
        assert_eq!(next_selection(Some(5), HOME, 10, 4), 0);
        assert_eq!(next_selection(Some(5), END, 10, 4), 9);
    }

    #[test]
    fn the_name_column_takes_the_spare_width() {
        let widths = column_widths(&COLUMNS, 1000, 96);
        assert_eq!(widths.iter().sum::<i32>(), 1000);
        let fixed: i32 = COLUMNS.iter().skip(1).map(|c| c.width).sum();
        assert_eq!(widths[0], 1000 - fixed);
        // Too narrow a window keeps the name at its minimum.
        assert_eq!(column_widths(&COLUMNS, 100, 96)[0], COLUMNS[0].width);
        // At 200% the fixed columns double.
        assert_eq!(column_widths(&COLUMNS, 3000, 192)[1], COLUMNS[1].width * 2);
    }

    #[test]
    fn the_state_cell_shows_the_reason() {
        let mut row = sample(1, "x", UiState::Metadata);
        row.reason = Some("waiting for metadata".into());
        assert_eq!(row_cells(&row, false)[1], "waiting for metadata");
        row.reason = Some("no seeds".into());
        assert_eq!(row_cells(&row, false)[1], "metadata: no seeds");
    }

    #[test]
    fn row_hit_testing_scales_with_dpi() {
        // At 200% every metric doubles, and a click must land on the same row.
        let st = state_with(vec![
            sample(1, "a", UiState::Downloading),
            sample(2, "b", UiState::Downloading),
        ]);
        let dpi = 192;
        let header = rows_top(dpi);
        let row = scale(ROW_H, dpi);
        assert_eq!(header, (TOOLBAR_HEIGHT + HEADER_H) * 2);
        assert_eq!(row_at(&st, header - 1, header, row, 20), None);
        assert_eq!(row_at(&st, header + 2, header, row, 20), Some(1));
        assert_eq!(row_at(&st, header + row + 2, header, row, 20), Some(2));
    }

    #[test]
    fn the_status_bar_reports_the_required_fields() {
        let sb = StatusBar {
            download_rate: 2048,
            upload_rate: 1024,
            total_peers: 5,
            listen_port: 6881,
            mapping: "mapped".into(),
            threads: 6,
            private_bytes: 40 * 1024 * 1024,
            budget_refusals: 0,
            vpn: None,
        };
        let text = format_status(&sb);
        for expected in ["2.0 KB/s", "1.0 KB/s", "peers 5", "6881", "mapped"] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        // The support figures are not in the main status text.
        assert!(!text.contains("MiB") && !text.contains("thread"), "{text}");
        // The thread count stays in the status bar, on its own (NFR-13).
        assert_eq!(format_threads(&sb), "6 threads");
        assert_eq!(format_threads(&StatusBar { threads: 1, ..sb.clone() }), "1 thread");
        // About carries every support figure.
        let about = about_text(&StatusBar { budget_refusals: 3, ..sb });
        for expected in ["Threads: 6", "Private memory: 40.0 MiB", "memory budget: 3"] {
            assert!(about.contains(expected), "missing {expected}: {about}");
        }
    }

    #[test]
    fn the_vpn_indicator_shows_only_with_a_tunnel() {
        use crate::model::VpnStatus;
        let mut sb = StatusBar::default();
        assert_eq!(format_vpn(&sb), "");
        assert_eq!(format_vpn_tooltip(&sb), "");
        sb.vpn = Some(VpnStatus {
            connected: true,
            address: Some("10.2.0.2".into()),
            traffic: Some(crate::model::VpnTraffic {
                sent: 1024,
                received: 0,
            }),
            kind: VpnKind::Embedded {
                config_filename: Some("Work VPN.conf".into()),
                endpoint: "198.51.100.7:51820".parse().unwrap(),
                handshake_age: Some(std::time::Duration::from_secs(12)),
            },
        });
        assert!(format_vpn(&sb).ends_with("VPN connected (10.2.0.2)"));
        let tooltip = format_vpn_tooltip(&sb);
        assert!(tooltip.contains("\r\nConfiguration file: Work VPN.conf\r\n"));
        assert!(tooltip.contains("Peer endpoint: 198.51.100.7:51820"));
        assert!(tooltip.contains("Last handshake: 12 s ago"));
        assert!(tooltip.contains("Tunnel IPv4: 10.2.0.2"));
        assert!(tooltip.contains(
            "Encrypted tunnel traffic (this session)\r\nSent: 1.0 KB (1024 B)\r\nReceived: 0 B"
        ));
        assert!(tooltip.contains("Delivery is unverified"));

        sb.vpn = Some(VpnStatus {
            connected: false,
            address: None,
            traffic: None,
            kind: VpnKind::Adapter {
                name: "Work VPN".into(),
                index: None,
            },
        });
        assert!(format_vpn(&sb).ends_with("VPN down: traffic blocked"));
        let tooltip = format_vpn_tooltip(&sb);
        assert!(tooltip.contains("Interface: Work VPN"));
        assert!(!tooltip.contains("Configuration file:"));
        assert!(tooltip.contains("Status: Adapter unavailable"));
        assert!(tooltip.contains("Adapter traffic (all applications): unavailable"));
        assert!(tooltip.contains("Kill switch active"));
    }

    #[test]
    fn vpn_tooltip_refreshes_without_hiding_or_moving() {
        /// The test window's procedure: everything goes to the default.
        ///
        /// # Safety
        ///
        /// Called by Windows for the test window, with a message's genuine
        /// parameters.
        unsafe extern "system" fn test_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            // SAFETY: the message's own parameters, passed on unchanged.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }

        /// # Safety
        ///
        /// Called by Windows as a subclass procedure, with a message's
        /// genuine parameters.
        unsafe extern "system" fn watch_visibility(
            hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize,
        ) -> LRESULT {
            // SAFETY: for WM_WINDOWPOSCHANGING, `lparam` is a WINDOWPOS the
            // system owns for the duration of the message; it is read only
            // after the message check. The other calls take the tooltip by
            // handle and pass the message on unchanged.
            unsafe {
                if message == WM_SHOWWINDOW
                    || (message == WM_WINDOWPOSCHANGING
                        && (*(lparam.0 as *const WINDOWPOS)).flags.0
                            & (SWP_SHOWWINDOW | SWP_HIDEWINDOW).0 != 0)
                {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
                }
                DefSubclassProc(hwnd, message, wparam, lparam)
            }
        }

        let mut state = state_with(Vec::new());
        state.model.status.vpn = Some(crate::model::VpnStatus {
            connected: true,
            address: Some("10.2.0.2".into()),
            traffic: Some(crate::model::VpnTraffic {
                sent: 123,
                received: 456,
            }),
            kind: VpnKind::Embedded {
                config_filename: Some("Work VPN.conf".into()),
                endpoint: "198.51.100.7:51820".parse().unwrap(),
                handshake_age: Some(Duration::from_secs(12)),
            },
        });
        // SAFETY: the test window's user data points at `state`, a local
        // that outlives the window, which is destroyed at the end of this
        // block. The subclass is removed before then. GetWindowRect fills
        // live RECTs, and every other call takes a window by handle.
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None).unwrap().into();
            // A window of the main window's class, so `state_of` takes it.
            let class = to_wide(&window_class("a10-tooltip-test"));
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(test_proc),
                hInstance: instance,
                lpszClassName: PCWSTR(class.as_ptr()),
                ..Default::default()
            });
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), None, WS_POPUP, 0, 0, 300, 100,
                None, None, instance, None,
            )
            .unwrap();
            SetWindowLongPtrW(window, GWLP_USERDATA, &mut state as *mut AppState as isize);
            create_controls(window);
            let tooltip = state.vpn_tooltip.as_mut().expect("VPN tooltip created");
            let start = Instant::now();
            tooltip.update(&state.model.status, true, start);
            assert!(!IsWindowVisible(tooltip.window).as_bool());
            tooltip.update(&state.model.status, true, start + Duration::from_millis(500));
            assert!(IsWindowVisible(tooltip.window).as_bool());
            assert!(tooltip.text.contains("Configuration file: Work VPN.conf"));
            assert!(tooltip.text.contains("Sent: 123 B\r\nReceived: 456 B"));
            let mut initial_bounds = RECT::default();
            GetWindowRect(tooltip.window, &mut initial_bounds).unwrap();

            assert!(SetWindowSubclass(
                tooltip.window, Some(watch_visibility), 1, 0,
            ).as_bool());
            for tick in 1..=8 {
                let sent = 123 + tick;
                state.model.status.vpn.as_mut().unwrap().traffic = Some(crate::model::VpnTraffic {
                    sent,
                    received: 456,
                });
                tooltip.update(&state.model.status, true, start + Duration::from_secs(tick));
                assert!(IsWindowVisible(tooltip.window).as_bool());
                assert!(tooltip.text.contains(&format!("Sent: {sent} B\r\nReceived: 456 B")));
                let mut bounds = RECT::default();
                GetWindowRect(tooltip.window, &mut bounds).unwrap();
                assert_eq!(bounds, initial_bounds);
            }
            assert_eq!(GetWindowLongPtrW(tooltip.window, GWLP_USERDATA), 0);
            let _ = RemoveWindowSubclass(tooltip.window, Some(watch_visibility), 1);
            tooltip.update(&state.model.status, false, start + Duration::from_secs(9));
            assert!(!IsWindowVisible(tooltip.window).as_bool());
            DestroyWindow(window).unwrap();
        }
    }

    #[test]
    fn a_small_memory_figure_stays_readable() {
        // A value under 10 MiB must not round down to "0 MiB".
        let sb = StatusBar {
            download_rate: 0,
            upload_rate: 0,
            total_peers: 0,
            listen_port: 6881,
            mapping: "unmapped".into(),
            threads: 5,
            private_bytes: 2 * 1024 * 1024,
            budget_refusals: 0,
            vpn: None,
        };
        let text = about_text(&sb);
        assert!(text.contains("2.0 MiB"), "small values keep a decimal: {text}");
    }

    #[test]
    fn a_hit_test_scales_with_the_column_metrics() {
        // The name column ends where the state column begins, at any DPI.
        let dpi = 192;
        let name = scale(COLUMNS[0].width, dpi);
        let state = scale(COLUMNS[1].width, dpi);
        assert_eq!(name, 280);
        assert_eq!(state, 260);
    }
}

















