//! What the menus, buttons and keys do (FR-40), and the confirmations they ask for.

use crate::model::{Command, TorrentRow};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, OpenClipboard,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{St, BTN_ADD, BTN_MAGNET, BTN_PAUSE, BTN_REMOVE, BTN_START, BTN_VERIFY, ENCRYPTION_ITEMS, IDM_EDIT_OPEN_FOLDER, IDM_EDIT_PAUSE, IDM_EDIT_PRIORITY_HIGH, IDM_EDIT_PRIORITY_LOW, IDM_EDIT_PRIORITY_NORMAL, IDM_EDIT_REMOVE_DELETE, IDM_EDIT_REMOVE_KEEP, IDM_EDIT_REVERIFY, IDM_EDIT_SELECT_ALL, IDM_EDIT_SET_LIMITS, IDM_EDIT_SET_LOCATION, IDM_EDIT_START, IDM_EDIT_TRACKERS, IDM_FILE_ADD, IDM_FILE_ADD_MAGNET, IDM_FILE_EXIT, IDM_FILE_PASTE, IDM_HELP_ABOUT, IDM_OPTIONS_ASK_DIR, IDM_OPTIONS_DOWNLOAD_DIR, IDM_OPTIONS_ENCRYPT_OFF, IDM_OPTIONS_ENCRYPT_PREFERRED, IDM_OPTIONS_ENCRYPT_REQUIRED, IDM_OPTIONS_LOG, IDM_OPTIONS_SETTINGS, IDM_PICK_DEFAULT_ORDER, IDM_PICK_FIRST_LAST, IDM_PICK_STREAM, IDM_PICK_SUPER_SEED, IDM_PLUGIN_SETTINGS, IDM_TRAY_EXIT, IDM_TRAY_PAUSE_ALL, IDM_TRAY_RESUME_ALL, IDM_TRAY_SHOW, IDM_VIEW_COMPACT, PICK_ORDER_BASE, PICK_ORDER_LIMIT, PLUGIN_MENU_BASE, TORRENT_PRIORITY_ITEMS, message_box, notify_box, to_wide};
use super::tray::{window_shown, show_window};
use super::menus::set_torrent_picking;
use super::open::queue_open;
use super::format::about_text;

/// Turn file logging on or off and keep the Options menu item's tick in step
/// (FR-60).
pub(super) fn set_logging(hwnd: HWND, enabled: bool) {
    if enabled {
        underpass_log::set_enabled(true);
        underpass_log::info!("logging enabled from the window");
    } else {
        underpass_log::info!("logging disabled from the window");
        underpass_log::set_enabled(false);
    }
    // SAFETY: a call on the window's own menu bar; a stale handle makes it
    // fail rather than misbehave.
    unsafe {
        let menu = GetMenu(hwnd);
        if !menu.is_invalid() {
            let state = if enabled { MF_CHECKED.0 } else { MF_UNCHECKED.0 };
            let _ = CheckMenuItem(menu, IDM_OPTIONS_LOG as u32, state);
        }
    }
}

/// Edit a torrent's speed and seeding limits and send them to the engine
/// (FR-9, FR-10).
fn change_limits(hwnd: HWND, st: St, id: i64) {
    // SAFETY: by St's invariant the state is live on this thread; the limits
    // are copied out before the dialog's modal loop.
    let (current, defaults) = unsafe {
        let Some(row) = (*st.0).model.row(id) else {
            return;
        };
        let current = crate::limits_dialog::Limits {
            download: row.download_limit,
            upload: row.upload_limit,
            seeding: row.seeding,
        };
        let defaults = (*st.0).model.settings.as_ref().map(|s| s.seeding).unwrap_or_default();
        (current, defaults)
    };
    let Some(new) = crate::limits_dialog::show(hwnd, current, defaults) else {
        return;
    };
    // SAFETY: St's invariant; a borrow for the send only.
    let _ = unsafe {
        (*st.0).tx.send(Command::SetLimits {
            id,
            seeding: new.seeding,
            download: new.download,
            upload: new.upload,
        })
    };
}

/// Edit a torrent's tracker list and send it to the engine (FR-72).
fn edit_trackers(hwnd: HWND, st: St, id: i64) {
    // SAFETY: by St's invariant the state is live on this thread; the list is
    // copied out before the dialog's modal loop.
    let current: Option<underpass_core::TrackerList> = unsafe {
        (*st.0).model.row(id).map(|row| row.trackers.iter().map(|t| (t.url.clone(), t.tier)).collect())
    };
    let Some(trackers) = current.and_then(|current| crate::tracker_dialog::show(hwnd, &current)) else {
        return;
    };
    // SAFETY: St's invariant; a borrow for the send only.
    let _ = unsafe { (*st.0).tx.send(Command::SetTrackers { id, trackers }) };
}

/// Translate a menu or button id into engine commands and send them.
///
/// Start, Pause, Re-verify and the two Removes act on every selected torrent;
/// the actions that open a prompt about one torrent use the first selected.
pub(super) fn handle_command(hwnd: HWND, st: St, id: i32) {
    // SAFETY: by St's invariant the state is live on this thread; the borrow
    // ends once `first` and `ids` are copied out.
    let (first, ids) = unsafe {
        let first = (*st.0).selected.first().copied();
        // Only rows that still exist: a removed torrent can linger in the
        // selection until the next click.
        let ids: Vec<i64> = (*st.0)
            .selected
            .iter()
            .copied()
            .filter(|id| (*st.0).model.row(*id).is_some())
            .collect();
        (first, ids)
    };

    if id==IDM_PLUGIN_SETTINGS{
        // SAFETY: St's invariant; the panel is cloned out, so nothing borrowed
        // from the state is held across the dialog's modal loop.
        let panel=unsafe{(*st.0).model.plugins.clone()};
        for command in crate::plugin_settings::show(hwnd,&panel){
            // SAFETY: St's invariant; a fresh borrow after the dialog has
            // closed, used only for the send.
            let _=unsafe{(*st.0).tx.send(command)};
        }
        return;
    }
    if id == IDM_PICK_DEFAULT_ORDER
        || id == IDM_PICK_FIRST_LAST
        || id == IDM_PICK_STREAM
        || id == IDM_PICK_SUPER_SEED
        || (PICK_ORDER_BASE..PICK_ORDER_LIMIT).contains(&id)
    {
        set_torrent_picking(st, &ids, id);
        return;
    }
    if id>=PLUGIN_MENU_BASE{
        // SAFETY: St's invariant; the menu list is borrowed only while
        // commands are sent on the channel, which does not re-enter the
        // window procedure.
        unsafe {
            let menus=&(*st.0).model.plugins.menus;
            if let Some(&(plugin,command,_))=menus.get((id-PLUGIN_MENU_BASE) as usize){
                for torrent in ids {let _=(*st.0).tx.send(Command::PluginAction{plugin:plugin.into(),command:command.into(),torrent:Some(torrent)});}
            }
        }
        return;
    }
    match id {
        BTN_ADD | IDM_FILE_ADD => {
            match crate::dialog::choose_torrent_file(hwnd) {
                crate::DialogResult::Chosen(path) => {
                    queue_open(hwnd, st, vec![path.display().to_string()]);
                }
                crate::DialogResult::Failed(msg) => {
                    // The failure is shown and logged (FR-50).
                    message_box(hwnd, "Underpass", &format!("The file dialog failed.\n\n{msg}"));
                    underpass_log::error!("file dialog failed: {msg}");
                }
                _ => {}
            }
            return;
        }
        BTN_MAGNET | IDM_FILE_ADD_MAGNET => {
            // A magnet already on the clipboard fills the prompt, so adding
            // one is paste-free.
            let clip = clipboard_text(hwnd).unwrap_or_default();
            let items = crate::input::classify(&crate::input::clipboard_lines(&clip));
            let on_clipboard = items.magnets.into_iter().chain(items.urls).next();
            match crate::dialog::prompt_for_magnet(hwnd, on_clipboard.as_deref()) {
                crate::DialogResult::Typed(uri) => queue_open(hwnd, st, vec![uri]),
                crate::DialogResult::Failed(msg) => {
                    message_box(hwnd, "Underpass", &format!("The prompt failed.\n\n{msg}"));
                    underpass_log::error!("magnet prompt failed: {msg}");
                }
                _ => {}
            }
            return;
        }
        IDM_FILE_PASTE => {
            let clip = clipboard_text(hwnd).unwrap_or_default();
            let lines: Vec<String> = crate::input::clipboard_lines(&clip)
                .into_iter()
                .map(str::to_string)
                .collect();
            if crate::input::classify(&lines).is_empty() {
                notify_box(
                    hwnd,
                    "Underpass",
                    "The clipboard holds no torrent URL, magnet link, or .torrent file path.",
                );
            } else {
                queue_open(hwnd, st, lines);
            }
            return;
        }
        IDM_EDIT_SET_LOCATION => {
            // SAFETY: St's invariant; the row is last used to copy out its id
            // and folder, before the folder prompt's modal loop.
            let Some(row) = first.and_then(|t| unsafe { (*st.0).model.row(t) }) else { return };
            let (torrent, current) = (row.id, row.download_dir.clone());
            match crate::dialog::prompt_for_folder(hwnd, &current) {
                crate::DialogResult::Chosen(dir) => {
                    // SAFETY: St's invariant; a fresh borrow after the prompt
                    // has closed, used only for the send.
                    let _ = unsafe { (*st.0).tx.send(Command::SetLocation {
                        id: torrent,
                        dir: dir.display().to_string(),
                    }) };
                }
                crate::DialogResult::Failed(msg) => {
                    message_box(hwnd, "Underpass", &format!("The prompt failed.\n\n{msg}"));
                    underpass_log::error!("folder prompt failed: {msg}");
                }
                _ => {}
            }
            return;
        }
        IDM_EDIT_SET_LIMITS => {
            if let Some(torrent) = first {
                change_limits(hwnd, st, torrent);
            }
            return;
        }
        IDM_EDIT_TRACKERS => {
            if let Some(torrent) = first {
                edit_trackers(hwnd, st, torrent);
            }
            return;
        }
        IDM_EDIT_OPEN_FOLDER => {
            // SAFETY: St's invariant; `open_folder` copies what it needs from
            // the row and hands the rest to its own thread, calling nothing
            // that re-enters the window procedure.
            if let Some(row) = first.and_then(|t| unsafe { (*st.0).model.row(t) }) {
                open_folder(row);
            }
            return;
        }
        IDM_EDIT_SELECT_ALL => {
            // The first selected row stays first, so the piece map does not
            // jump to another torrent.
            let mut all: Vec<i64> = first.into_iter().collect();
            // SAFETY: St's invariant; the borrows last for these two
            // statements, which call nothing that re-enters the window
            // procedure.
            unsafe {
                all.extend((*st.0).visible_rows().map(|r| r.id).filter(|id| Some(*id) != first));
                (*st.0).selected = all;
            }
            // SAFETY: a call on the window's own handle; a stale one makes it
            // fail rather than misbehave.
            let _ = unsafe { InvalidateRect(hwnd, None, false) };
            return;
        }
        super::IDM_HELP_UPDATE => {
            // SAFETY: St's invariant; a borrow for the send only.
            let _ = unsafe { (*st.0).tx.send(Command::CheckForUpdates) };
            return;
        }
        super::IDM_HELP_UPDATE_WEEKLY => {
            super::update::toggle_weekly(hwnd, st);
            return;
        }
        IDM_HELP_ABOUT => {
            // SAFETY: St's invariant; the text is built before the dialog
            // opens, and nothing borrowed from the state outlives this line.
            let text = about_text(unsafe { &(*st.0).model.status });
            crate::about_dialog::show(hwnd, text);
            return;
        }
        // Options > Settings (FR-56). The engine saves and applies what the
        // dialog sends; the next snapshot shows the result.
        IDM_OPTIONS_SETTINGS => {
            // SAFETY: St's invariant; the settings and the command sender are
            // cloned out, so nothing borrows the state through the dialog's
            // modal loop, which re-enters the window procedure.
            match unsafe { (*st.0).model.settings.clone().map(|saved| (saved, (*st.0).tx.clone())) } {
                Some((saved, tx)) => {
                    let shown = crate::settings_dialog::show(hwnd, &saved, &tx);
                    if let Some(command) = shown {
                        if let Command::ApplySettings { settings, .. } = &command {
                            // Like the menu items, the window reflects the
                            // choice at once rather than at the next snapshot.
                            // SAFETY: St's invariant; plain writes after the
                            // dialog has closed.
                            unsafe {
                                (*st.0).model.default_download_dir = settings.default_download_dir.clone();
                                (*st.0).model.encryption = settings.encryption;
                            }
                            sync_ask_dir_check(hwnd, st);
                            sync_encryption_check(hwnd, st);
                        }
                        // SAFETY: St's invariant; a borrow for the send only.
                        let _ = unsafe { (*st.0).tx.send(command) };
                    }
                }
                None => notify_box(hwnd, "Settings", "The settings are still loading. Try again in a moment."),
            }
            return;
        }
        // Options > Default download folder: adds save there without asking.
        IDM_OPTIONS_DOWNLOAD_DIR => {
            choose_default_download_dir(hwnd, st);
            return;
        }
        // Checking the last-used option clears the fixed default folder.
        IDM_OPTIONS_ASK_DIR => {
            // SAFETY: St's invariant; a read of one field, finished before
            // either branch runs.
            if unsafe { (*st.0).model.default_download_dir.is_some() } {
                set_default_download_dir(hwnd, st, None);
            } else {
                choose_default_download_dir(hwnd, st);
            }
            return;
        }
        // Options > Protocol encryption. The engine saves it; the check
        // moves at once rather than at the next snapshot.
        IDM_OPTIONS_ENCRYPT_PREFERRED | IDM_OPTIONS_ENCRYPT_REQUIRED | IDM_OPTIONS_ENCRYPT_OFF => {
            if let Some(&(_, mode, _)) = ENCRYPTION_ITEMS.iter().find(|&&(item, ..)| item == id) {
                // SAFETY: St's invariant; a write and a send, neither of which
                // re-enters the window procedure.
                unsafe {
                    (*st.0).model.encryption = mode;
                    let _ = (*st.0).tx.send(Command::SetEncryption(mode));
                }
                sync_encryption_check(hwnd, st);
            }
            return;
        }
        // Options > Enable logging toggles the process-wide log (FR-60).
        IDM_OPTIONS_LOG => {
            set_logging(hwnd, !underpass_log::is_enabled());
            return;
        }
        // The tray's Show or Hide is a window action rather than an engine
        // command. Hiding needs the icon, which is the only way back.
        IDM_TRAY_SHOW => {
            // SAFETY: St's invariant; `tray` is copied out before ShowWindow,
            // which sends messages to the window, and a stale handle makes
            // ShowWindow fail rather than misbehave.
            unsafe {
                if window_shown(hwnd) && (*st.0).tray {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    show_window(hwnd);
                }
            }
            return;
        }
        // Exit stops the engine and then closes the window (FR-48).
        IDM_FILE_EXIT | IDM_TRAY_EXIT => {
            super::placement::save(hwnd, st);
            // SAFETY: St's invariant; a write and a send, then a post that
            // returns without waiting, so nothing re-enters the window
            // procedure while the state is borrowed.
            unsafe {
                (*st.0).exiting = true;
                let _ = (*st.0).tx.send(Command::ExitRequested);
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            return;
        }
        IDM_VIEW_COMPACT => {
            // SAFETY: St's invariant; the flag is read and written around
            // menu-bar calls and InvalidateRect, none of which sends a
            // message; a stale handle makes them fail.
            unsafe {
                (*st.0).compact = !(*st.0).compact;
                let menu = GetMenu(hwnd);
                if !menu.is_invalid() {
                    let state = if (*st.0).compact { MF_CHECKED.0 } else { MF_UNCHECKED.0 };
                    let _ = CheckMenuItem(menu, IDM_VIEW_COMPACT as u32, state);
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
            return;
        }
        _ => {}
    }

    let cmds: Vec<Command> = match id {
        BTN_START | IDM_EDIT_START => ids.iter().map(|t| Command::Start(*t)).collect(),
        BTN_PAUSE | IDM_EDIT_PAUSE => ids.iter().map(|t| Command::Pause(*t)).collect(),
        IDM_EDIT_PRIORITY_NORMAL | IDM_EDIT_PRIORITY_HIGH | IDM_EDIT_PRIORITY_LOW => {
            let priority = TORRENT_PRIORITY_ITEMS.iter()
                .find(|&&(command, _)| command == id)
                .expect("torrent priority menu command").1;
            ids.iter()
                .copied()
                .filter(|id| *id > 0)
                .map(|id| Command::SetTorrentPriority { id, priority })
                .collect()
        }
        BTN_VERIFY | IDM_EDIT_REVERIFY => ids.iter().map(|t| Command::Reverify(*t)).collect(),
        BTN_REMOVE | IDM_EDIT_REMOVE_KEEP if super::removal::confirm(hwnd, st, &ids, false) => ids
            .iter()
            .map(|t| Command::Remove { id: *t, delete_data: false })
            .collect(),
        // Deleting data asks first, naming the files (FR-49).
        IDM_EDIT_REMOVE_DELETE if super::removal::confirm(hwnd, st, &ids, true) => ids
            .iter()
            .map(|t| Command::Remove { id: *t, delete_data: true })
            .collect(),
        IDM_TRAY_PAUSE_ALL => vec![Command::PauseAll],
        IDM_TRAY_RESUME_ALL => vec![Command::StartAll],
        _ => return,
    };
    // SAFETY: St's invariant; a fresh borrow after any confirmation has
    // closed, for writes and sends that do not re-enter the window procedure.
    unsafe {
        if cmds.iter().any(|c| matches!(c, Command::Remove { .. })) {
            (*st.0).selected.clear();
            (*st.0).anchor = None;
            let _ = InvalidateRect(hwnd, None, false);
        }
        // A closed channel simply means the app is shutting down.
        for cmd in cmds {
            let _ = (*st.0).tx.send(cmd);
        }
    }
}

/// Pick the folder every add saves into without asking (FR-5).
pub(super) fn choose_default_download_dir(hwnd: HWND, st: St) {
    // SAFETY: St's invariant; the folder is cloned out before the picker's
    // modal loop.
    let initial = unsafe {
        (*st.0)
            .model
            .default_download_dir
            .clone()
            .or_else(|| (*st.0).model.last_download_dir.clone())
    }
    .unwrap_or_else(crate::dialog::default_download_dir);
    match crate::dialog::choose_folder(hwnd, "Default download folder", &initial) {
        crate::DialogResult::Chosen(dir) => {
            set_default_download_dir(hwnd, st, Some(dir.display().to_string()));
        }
        crate::DialogResult::Failed(msg) => {
            message_box(hwnd, "Underpass", &format!("The folder picker failed.\n\n{msg}"));
            underpass_log::error!("folder picker failed: {msg}");
        }
        _ => {}
    }
}

/// Tell the engine, which saves the setting, and apply it here at once so an
/// add made before the next snapshot already sees it.
pub(super) fn set_default_download_dir(hwnd: HWND, st: St, dir: Option<String>) {
    // SAFETY: St's invariant; a write and a send, neither of which re-enters
    // the window procedure.
    unsafe {
        (*st.0).model.default_download_dir = dir.clone();
        let _ = (*st.0).tx.send(Command::SetDefaultDownloadDir(dir));
    }
    sync_ask_dir_check(hwnd, st);
}

/// Check the last-used folder option while no fixed folder is set.
pub(super) fn sync_ask_dir_check(hwnd: HWND, st: St) {
    // SAFETY: a read of one field of the state (live on this thread by St's
    // invariant) between calls on the window's own menu bar, which send no
    // message; a stale handle makes them fail.
    unsafe {
        let menu = GetMenu(hwnd);
        if menu.is_invalid() {
            return;
        }
        let ask = (*st.0).model.default_download_dir.is_none();
        let state = if ask { MF_CHECKED.0 } else { MF_UNCHECKED.0 };
        let _ = CheckMenuItem(menu, IDM_OPTIONS_ASK_DIR as u32, state);
    }
}

/// Check the encryption mode in force under Options > Protocol encryption.
pub(super) fn sync_encryption_check(hwnd: HWND, st: St) {
    // SAFETY: reads of one field of the state (live on this thread by St's
    // invariant) between calls on the window's own menu bar, which send no
    // message; a stale handle makes them fail.
    unsafe {
        let menu = GetMenu(hwnd);
        if menu.is_invalid() {
            return;
        }
        for (id, mode, _) in ENCRYPTION_ITEMS {
            let state = if (*st.0).model.encryption == mode { MF_CHECKED.0 } else { MF_UNCHECKED.0 };
            let _ = CheckMenuItem(menu, id as u32, state);
        }
    }
}

/// Show a torrent in Explorer: its own folder or file selected inside the
/// download folder, or the download folder itself when nothing is on disk yet.
///
/// The shell call runs on a short-lived thread, because Explorer can take a
/// moment and the window must not wait on disk (FR-42, FR-51).
pub(super) fn open_folder(row: &TorrentRow) {
    let dir = row.download_dir.clone();
    let top = crate::input::top_item(&row.files);
    let spawned = std::thread::Builder::new()
        .name("open-folder".into())
        .spawn(move || {
            // SAFETY: COM is initialised for this thread only, as the shell
            // asks of a ShellExecute caller, and uninitialised at the end.
            // Every string is a `w!` literal or a NUL-terminated `to_wide`
            // buffer that outlives its call.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
                let target = top
                    .map(|t| std::path::Path::new(&dir).join(t))
                    .filter(|p| p.exists());
                if let Some(target) = target {
                    let args = to_wide(&format!("/select,\"{}\"", target.display()));
                    ShellExecuteW(
                        None,
                        w!("open"),
                        w!("explorer.exe"),
                        PCWSTR(args.as_ptr()),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                } else if std::path::Path::new(&dir).is_dir() {
                    let path = to_wide(&dir);
                    ShellExecuteW(
                        None,
                        w!("open"),
                        PCWSTR(path.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                } else {
                    let body = to_wide(&format!(
                        "The folder {dir} does not exist yet.\n\nIt is created when the first piece is saved."
                    ));
                    crate::theme::message_box(
                        HWND::default(),
                        PCWSTR(body.as_ptr()),
                        w!("Underpass"),
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                CoUninitialize();
            }
        });
    if let Err(e) = spawned {
        underpass_log::error!("could not open the folder: {e}");
    }
}

/// The clipboard's text, if it holds any.
pub(super) fn clipboard_text(hwnd: HWND) -> Option<String> {
    // SAFETY: the clipboard is opened here and closed before returning, so
    // the handle GetClipboardData gives stays valid while it is read. The
    // memory is locked for the read and unlocked after, and the read stops
    // at the first NUL or at the end of the block, whichever comes first,
    // so it stays inside the locked memory even if the text is unterminated.
    unsafe {
        OpenClipboard(hwnd).ok()?;
        let text = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let global = HGLOBAL(handle.0);
            let ptr = GlobalLock(global) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let units = std::slice::from_raw_parts(ptr, GlobalSize(global) / 2);
            let len = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
            let text = String::from_utf16_lossy(&units[..len]);
            let _ = GlobalUnlock(global);
            Some(text)
        })();
        let _ = CloseClipboard();
        text
    }
}
