//! The notification-area icon and its menu (FR-48).

use crate::model::{TorrentRow, UiState, ViewModel};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
    NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{St, IDM_FILE_ADD, IDM_FILE_ADD_MAGNET, IDM_TRAY_EXIT, IDM_TRAY_PAUSE_ALL, IDM_TRAY_RESUME_ALL, IDM_TRAY_SHOW, TRAY_ICON_ID, WM_TRAY, to_wide};
use super::commands::handle_command;
use super::format::tray_tip;

/// The message Explorer broadcasts when its taskbar is created, which is when
/// a notification-area icon has to be added again.
pub(super) fn taskbar_created() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: registering a message name is a lookup with no preconditions.
    *ID.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

/// Build the tray icon's context menu (FR-48). The first item's label and the
/// greyed items are set each time the menu opens, in [`prepare_tray_menu`].
pub(super) fn create_tray_menu() -> Option<HMENU> {
    // SAFETY: `menu` is the popup menu created here, and every label is a
    // static NUL-terminated `w!` literal that AppendMenuW copies, or null for
    // a separator, which takes no text.
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_SHOW as usize, w!("&Show Underpass"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_FILE_ADD as usize, w!("&Add torrent file..."));
        let _ = AppendMenuW(menu, MF_STRING, IDM_FILE_ADD_MAGNET as usize, w!("Add &magnet link..."));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_PAUSE_ALL as usize, w!("&Pause all"));
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_RESUME_ALL as usize, w!("&Resume all"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_EXIT as usize, w!("E&xit"));
        Some(menu)
    }
}

/// True when the window is on screen, as opposed to hidden in the tray or
/// minimised.
pub(super) fn window_shown(hwnd: HWND) -> bool {
    // SAFETY: two queries on a window handle; a stale handle reads as not
    // visible, it does not misbehave.
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

/// Whether "Pause all" and "Resume all" have anything to act on.
pub(super) fn tray_can_pause_resume(model: &ViewModel) -> (bool, bool) {
    let halted = |row: &TorrentRow| matches!(row.state, UiState::Paused | UiState::Stopped);
    let pause = model.torrents.iter().any(|row| !halted(row));
    let resume = model.torrents.iter().any(|row| halted(row) || row.state == UiState::Error);
    (pause, resume)
}

/// Bring the tray menu in step with the window and the torrents before it
/// opens: Show or Hide, and the items that would do nothing greyed.
pub(super) fn prepare_tray_menu(hwnd: HWND, st: St, menu: HMENU) {
    let shown = window_shown(hwnd);
    let label = if shown { w!("&Hide Underpass") } else { w!("&Show Underpass") };
    // Bold marks what a click on the icon does, which is always Show.
    let default = if shown { u32::MAX } else { IDM_TRAY_SHOW as u32 };
    // SAFETY: `label` is a static NUL-terminated `w!` literal; the calls
    // only change the menu by handle, and a stale handle makes them fail.
    unsafe {
        let _ = ModifyMenuW(
            menu,
            IDM_TRAY_SHOW as u32,
            MF_BYCOMMAND | MF_STRING,
            IDM_TRAY_SHOW as usize,
            label,
        );
        let _ = SetMenuDefaultItem(menu, default, 0);
    }

    // SAFETY: `st` is live on the UI thread (St's invariant), and the shared
    // borrow of the model ends inside this pure count.
    let (pause, resume) = tray_can_pause_resume(unsafe { &(*st.0).model });
    // A disabled window has a dialog open, and a second one must not stack on
    // it.
    // SAFETY: a query on a window handle; a stale one reads as disabled.
    let idle = unsafe { IsWindowEnabled(hwnd).as_bool() };
    for (id, on) in [
        (IDM_FILE_ADD, idle),
        (IDM_FILE_ADD_MAGNET, idle),
        (IDM_TRAY_PAUSE_ALL, pause),
        (IDM_TRAY_RESUME_ALL, resume),
    ] {
        let flag = if on { MF_ENABLED } else { MF_GRAYED };
        // SAFETY: changes an item of the menu by handle; a stale handle makes
        // it fail.
        let _ = unsafe { EnableMenuItem(menu, id as u32, MF_BYCOMMAND | flag) };
    }
}

/// The notification-area icon as the shell is told about it, with `tip` as
/// its tooltip.
pub(super) fn tray_icon_data(hwnd: HWND, tip: &str) -> NOTIFYICONDATAW {
    // SAFETY: reads the class icon of a window by handle; a stale handle
    // gives 0, a null icon.
    let icon = unsafe { GetClassLongPtrW(hwnd, GCLP_HICON) };
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0),
        uCallbackMessage: WM_TRAY,
        hIcon: HICON(icon as _),
        ..Default::default()
    };
    let tip = to_wide(tip);
    // szTip is NUL-terminated, so its last slot stays zero.
    let shown = (tip.len() - 1).min(data.szTip.len() - 1);
    data.szTip[..shown].copy_from_slice(&tip[..shown]);
    data
}

/// Add the notification-area icon, which is how the window comes back after a
/// close or a minimise (FR-48).
///
/// Returns false when the shell refused the icon, in which case the window
/// keeps its taskbar button so it stays reachable.
pub(super) fn add_tray_icon(hwnd: HWND, tip: &str) -> bool {
    let data = tray_icon_data(hwnd, tip);
    // SAFETY: `data` is a whole NOTIFYICONDATAW with its cbSize set, read by
    // the shell only during the call.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != BOOL(0);
    if !added {
        underpass_log::warn!("the tray icon could not be added; closing will minimise");
    }
    added
}

/// Keep the tray tooltip's rates and counts current. Called on the repaint
/// timer, but the shell is told at most once a second.
pub(super) fn refresh_tray_tip(hwnd: HWND, st: St) {
    // SAFETY: `st` is live on the UI thread (St's invariant); these reads
    // make no call that can re-enter the window procedure, and the tip is
    // built into a new String, so no borrow outlives the block.
    let tip = unsafe {
        if !(*st.0).tray || (*st.0).tray_tip_at.elapsed() < std::time::Duration::from_secs(1) {
            return;
        }
        let tip = tray_tip(&(*st.0).model);
        if tip == (*st.0).tray_tip {
            return;
        }
        tip
    };
    let mut data = tray_icon_data(hwnd, &tip);
    data.uFlags = NIF_TIP;
    // SAFETY: `data` is a whole NOTIFYICONDATAW with its cbSize set, read by
    // the shell only during the call.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    // SAFETY: `st` is live on the UI thread (St's invariant), and the shell
    // call above has returned, so nothing else is using the state.
    unsafe {
        (*st.0).tray_tip = tip;
        (*st.0).tray_tip_at = std::time::Instant::now();
    }
}

/// Take the notification-area icon down on exit (FR-48).
pub(super) fn remove_tray_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    // SAFETY: `data` is a NOTIFYICONDATAW with its cbSize set, read by the
    // shell only during the call.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

/// Show the window at the start, or bring it back from the tray, maximised
/// if it was (FR-48).
pub(super) fn show_window(hwnd: HWND) {
    // SAFETY: `st` is live on the UI thread (St's invariant); the flag is
    // taken before the calls below, which re-enter the window procedure.
    let maximise = super::state_of(hwnd).is_some_and(|st| unsafe { std::mem::take(&mut (*st.0).show_maximised) });
    // SAFETY: calls on a window handle; a stale handle makes them fail.
    unsafe {
        // Only a minimised window is restored: restoring one that was hidden
        // while maximised would shrink it.
        let how = if maximise {
            SW_SHOWMAXIMIZED
        } else if IsIconic(hwnd).as_bool() {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        let _ = ShowWindow(hwnd, how);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// A click on the tray icon (FR-48).
pub(super) fn tray_message(hwnd: HWND, st: St, event: u32) {
    match event {
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_window(hwnd),
        // The keyboard's menu key on the focused icon arrives as
        // WM_CONTEXTMENU.
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            // SAFETY: `st` is live on the UI thread (St's invariant); the
            // menu handle is copied out, so no borrow is held.
            let Some(menu) = (unsafe { (*st.0).tray_menu }) else {
                return;
            };
            let mut point = POINT::default();
            // SAFETY: GetCursorPos writes only to this local point.
            if unsafe { GetCursorPos(&mut point) }.is_err() {
                return;
            }
            prepare_tray_menu(hwnd, st, menu);
            // The classic pairing: foreground first so the menu closes when
            // the user clicks away, then a null message once it is gone.
            // SAFETY: calls on the window's and the menu's handles; a stale
            // handle makes them fail. TrackPopupMenu runs a modal loop that
            // re-enters the window procedure, and no reference into the
            // state is held across it.
            let chosen = unsafe {
                let _ = SetForegroundWindow(hwnd);
                let chosen = TrackPopupMenu(
                    menu,
                    TRACK_POPUP_MENU_FLAGS(TPM_RIGHTBUTTON.0 | TPM_RETURNCMD.0),
                    point.x,
                    point.y,
                    0,
                    hwnd,
                    None,
                );
                let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
                chosen
            };
            let id = chosen.0 as i32;
            if id == 0 {
                return;
            }
            // The add dialogs belong to the window, so it comes back first.
            if matches!(id, IDM_FILE_ADD | IDM_FILE_ADD_MAGNET) {
                show_window(hwnd);
            }
            handle_command(hwnd, st, id);
        }
        _ => {}
    }
}
