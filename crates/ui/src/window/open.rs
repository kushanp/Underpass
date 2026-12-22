//! Adding torrents: dropped, pasted, forwarded or from the command line (FR-1), and the failure notices (FR-50).

use crate::model::{Command, Notice};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{St, IDM_OPTIONS_SETTINGS, TIMER_OPEN_RETRY, WM_OPEN_PENDING, WM_SHOW_NOTICES, message_box, notify_box, wide};
use super::commands::handle_command;

/// Review each torrent chosen from a picker, paste, drop, or forwarded launch.
pub(super) fn open_items(hwnd: HWND, st: St, raw: &[String]) {
    use underpass_model::command::{TorrentPreview, TorrentSource};

    let items = crate::input::classify(raw);
    if items.is_empty() {
        if !items.ignored.is_empty() {
            notify_box(
                hwnd,
                "Underpass",
                "Choose a .torrent file or paste a torrent URL or magnet link.",
            );
        }
        return;
    }
    if !items.ignored.is_empty() {
        underpass_log::info!("ignored {} item(s) that are not torrents", items.ignored.len());
    }

    // SAFETY: `st` is live on the UI thread (St's invariant); both folders
    // are cloned out, so no borrow of the state outlives the block.
    let (mut last_dir, default_dir) = unsafe {
        ((*st.0).model.last_download_dir.clone(), (*st.0).model.default_download_dir.clone())
    };
    let downloads = crate::dialog::default_download_dir();
    let sources = items.torrents.into_iter().map(TorrentSource::File)
        .chain(items.urls.into_iter().map(TorrentSource::Url))
        .chain(items.magnets.into_iter().map(TorrentSource::Magnet));
    for source in sources {
        let waiting = match &source {
            TorrentSource::File(_) => "Reading torrent file…",
            TorrentSource::Url(_) => "Fetching torrent file…",
            TorrentSource::Magnet(_) => "Looking for peers and fetching torrent metadata…",
        };
        let directory = default_dir
            .clone()
            .unwrap_or_else(|| crate::input::suggested_dir(last_dir.as_deref(), &downloads));
        let preview = TorrentPreview::default();
        // SAFETY: `st` is live on the UI thread (St's invariant); a channel
        // send cannot re-enter the window procedure, and the borrow of the
        // sender ends with it, before the dialog below opens.
        let sent = unsafe { (*st.0).tx.send(Command::PreviewTorrent { source, preview: preview.clone() }) };
        if sent.is_err() {
            message_box(hwnd, "Underpass", "The torrent engine is unavailable.");
            return;
        }
        let result = crate::add_dialog::show(hwnd, &directory, preview.clone(), waiting);
        preview.close();
        match result {
            Ok(Some(reviewed)) => {
                // A folder a plugin's rule picked for this content is not
                // the suggestion for the next torrent.
                if reviewed.prepared.suggested_dir.as_deref() != Some(reviewed.directory.as_str()) {
                    last_dir = Some(reviewed.directory.clone());
                }
                let add = Command::AddReviewedTorrent {
                    prepared: reviewed.prepared,
                    download_dir: reviewed.directory,
                    start: reviewed.start,
                    priorities: reviewed.priorities,
                    priority: reviewed.priority,
                };
                // SAFETY: `st` is live on the UI thread (St's invariant); the
                // dialog has closed, and a channel send cannot re-enter the
                // window procedure.
                if unsafe { (*st.0).tx.send(add) }.is_err() {
                    message_box(hwnd, "Underpass", "The torrent engine is unavailable.");
                    return;
                }
            }
            Ok(None) => continue,
            Err(e) => {
                message_box(hwnd, "Underpass", &format!("Could not open the add torrent dialog. {e}"));
                return;
            }
        }
    }
}

/// Queue items to add and have the window add them once it is free. Drops,
/// a second launch and the command line all arrive this way, so their
/// prompts open from the message loop rather than inside the message that
/// delivered them.
pub(super) fn queue_open(hwnd: HWND, st: St, items: Vec<String>) {
    if items.is_empty() {
        return;
    }
    // SAFETY: `st` is live on the UI thread (St's invariant), and extending
    // the queue calls nothing that can re-enter the window procedure.
    unsafe { (*st.0).pending_open.extend(items) };
    // SAFETY: posts to a window by handle without waiting; a stale handle
    // makes it fail.
    let _ = unsafe { PostMessageW(hwnd, WM_OPEN_PENDING, WPARAM(0), LPARAM(0)) };
}

/// Add the queued items, unless an add is already prompting or the engine has
/// not sent its first snapshot (which carries the last folder used).
pub(super) fn run_pending_open(hwnd: HWND, st: St) {
    // SAFETY: `st` is live on the UI thread (St's invariant). SetTimer does
    // not call the window procedure, and the queue is moved out, so no
    // reference into the state is held when this block ends.
    let items = unsafe {
        if (*st.0).opening || (*st.0).pending_open.is_empty() {
            return;
        }
        if (*st.0).model.revision == 0 {
            // Try again shortly; the first snapshot is moments away.
            SetTimer(hwnd, TIMER_OPEN_RETRY, 200, None);
            return;
        }
        (*st.0).opening = true;
        std::mem::take(&mut (*st.0).pending_open)
    };
    open_items(hwnd, st, &items);
    // SAFETY: `st` is live on the UI thread (St's invariant), and the prompts
    // have closed. PostMessageW only queues, so it does not re-enter the
    // window procedure while the notices are borrowed.
    unsafe {
        (*st.0).opening = false;
        if !unseen_notices(&(*st.0).model.notices, (*st.0).notice_seen).is_empty() {
            let _ = PostMessageW(hwnd, WM_SHOW_NOTICES, WPARAM(0), LPARAM(0));
        }
        // Anything that arrived while the prompt was open goes next.
        if !(*st.0).pending_open.is_empty() {
            let _ = PostMessageW(hwnd, WM_OPEN_PENDING, WPARAM(0), LPARAM(0));
        }
    }
}

/// The notices newer than `seen`, oldest first.
pub(super) fn unseen_notices(notices: &[Notice], seen: u64) -> Vec<&Notice> {
    notices.iter().filter(|n| n.seq > seen).collect()
}

/// The text of the failure dialog: one notice as it is, several as a list.
pub(super) fn notice_text(notices: &[&Notice]) -> String {
    match notices {
        [one] => one.message.clone(),
        many => {
            let mut text = format!("{} actions failed:\n\n", many.len());
            for n in many {
                text.push_str(&format!("- {}\n", n.message));
            }
            text
        }
    }
}

/// Warn at startup that no download folder is set, and offer to open
/// Settings to set one.
pub(super) fn warn_without_download_dir(hwnd: HWND, st: St) {
    // SAFETY: `st` is live on the UI thread (St's invariant), and these reads
    // and the one write call nothing that can re-enter the window procedure.
    unsafe {
        if (*st.0).model.default_download_dir.is_some() {
            return;
        }
        // An add that arrived meanwhile goes first; check again after it.
        if (*st.0).opening || !(*st.0).pending_open.is_empty() {
            (*st.0).download_dir_checked = false;
            return;
        }
    }
    let body = wide(DOWNLOAD_DIR_WARNING);
    // SAFETY: `body` is a NUL-terminated wide string that lives past the
    // call, and the title is a static `w!` literal. The box's modal loop
    // re-enters the window procedure, and no reference into the state is
    // held across it.
    let answer = unsafe {
        crate::theme::message_box(
            hwnd,
            PCWSTR(body.as_ptr()),
            w!("No download folder set"),
            MB_YESNO | MB_ICONWARNING,
        )
    };
    if answer == IDYES {
        handle_command(hwnd, st, IDM_OPTIONS_SETTINGS);
    }
}

/// What the startup warning says when no download folder is set.
pub(super) const DOWNLOAD_DIR_WARNING: &str = "No download folder is set.\n\n\
Each new torrent asks where to save, suggesting the last folder used, or \
your Downloads folder. Torrents added without that question, such as from \
the command line or RPC, save to your Downloads folder.\n\n\
Set a download folder now?";

/// Show the failures the user has not seen, in one dialog, and note them as
/// seen (FR-50). Failures that arrive while it is open follow in another.
pub(super) fn show_notices(hwnd: HWND, st: St) {
    // SAFETY: `st` is live on the UI thread (St's invariant); the notices
    // are cloned out, so no reference into the state is held when the box
    // below opens.
    let fresh: Vec<Notice> = unsafe {
        if (*st.0).showing_notices || (*st.0).opening {
            return;
        }
        let fresh: Vec<Notice> = unseen_notices(&(*st.0).model.notices, (*st.0).notice_seen)
            .into_iter()
            .cloned()
            .collect();
        let Some(newest) = fresh.last().map(|n| n.seq) else { return };
        (*st.0).notice_seen = newest;
        (*st.0).showing_notices = true;
        fresh
    };
    let refs: Vec<&Notice> = fresh.iter().collect();
    message_box(hwnd, "Underpass", &notice_text(&refs));
    // SAFETY: `st` is live on the UI thread (St's invariant), and the box has
    // closed. PostMessageW only queues, so it does not re-enter the window
    // procedure while the notices are borrowed.
    unsafe {
        (*st.0).showing_notices = false;
        if !unseen_notices(&(*st.0).model.notices, (*st.0).notice_seen).is_empty() {
            let _ = PostMessageW(hwnd, WM_SHOW_NOTICES, WPARAM(0), LPARAM(0));
        }
    }
}
