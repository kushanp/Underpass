//! Help > Check for updates (FR-71). The engine does the check; this shows
//! the answer and offers the download page.

use super::tray::window_shown;
use super::{message_box, notify_box, wide, St, IDM_HELP_UPDATE, IDM_HELP_UPDATE_WEEKLY, WM_SHOW_UPDATE};
use crate::model::Command;
use underpass_model::view::UpdateStatus;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::*;

const TITLE: &str = "Check for updates";

/// Asked before the weekly check is turned on (NFR-40).
const WEEKLY_NOTE: &str = "Underpass will ask github.com once a week whether a newer version is out, \
and tell you if there is one. It does not download or install anything.\n\n\
GitHub will see your IP address and the date of your Underpass version.\n\n\
Turn on the weekly check?";

/// What to say about an answer, and whether to offer the download page.
fn answer_text(status: &UpdateStatus) -> (String, bool) {
    let here = underpass_version::VERSION;
    match status {
        UpdateStatus::UpToDate => (format!("You have the latest version of Underpass.\n\nVersion {here}"), false),
        UpdateStatus::Available(version) => (
            format!(
                "Underpass {version} is available. You have {here}.\n\n\
                 Open the download page? To update, exit Underpass and run the new setup program."
            ),
            true,
        ),
        UpdateStatus::NoRelease => (format!("No version of Underpass has been published yet.\n\nYou have {here}."), false),
        UpdateStatus::Failed(e) => (format!("Could not check for updates: {e}."), false),
    }
}

/// The number of an answer not shown yet.
fn unseen(st: St) -> Option<u64> {
    // SAFETY: `st` is live on the UI thread (St's invariant); a number is
    // copied out.
    unsafe {
        let seq = (*st.0).model.updates.result.as_ref()?.seq;
        (seq > (*st.0).update_seen).then_some(seq)
    }
}

/// Nothing else has the user's attention, and the window is on screen.
fn can_show(hwnd: HWND, st: St) -> bool {
    // SAFETY: a query on our own window, then flags read under St's invariant.
    unsafe {
        IsWindowEnabled(hwnd).as_bool()
            && window_shown(hwnd)
            && !(*st.0).opening
            && !(*st.0).showing_notices
            && (*st.0).pending_open.is_empty()
    }
}

/// Have an answer not shown yet shown from its own message. One that cannot
/// be shown now is tried again with the next snapshot.
pub(super) fn post_unseen(hwnd: HWND, st: St) {
    if unseen(st).is_some() && can_show(hwnd, st) {
        // SAFETY: posting a parameterless message to our own window.
        let _ = unsafe { PostMessageW(hwnd, WM_SHOW_UPDATE, WPARAM(0), LPARAM(0)) };
    }
}

pub(super) fn show(hwnd: HWND, st: St) {
    let Some(seq) = unseen(st).filter(|_| can_show(hwnd, st)) else {
        return;
    };
    // SAFETY: `st` is live on the UI thread (St's invariant); the answer is
    // cloned out before the box below runs its own message loop.
    let status = unsafe {
        (*st.0).update_seen = seq;
        (*st.0).model.updates.result.as_ref().map(|r| r.status.clone())
    };
    let Some(status) = status else { return };
    let (text, offer) = answer_text(&status);
    if !offer {
        if matches!(status, UpdateStatus::Failed(_)) {
            message_box(hwnd, TITLE, &text);
        } else {
            notify_box(hwnd, TITLE, &text);
        }
    } else if ask(hwnd, &text) {
        // A fixed address: nothing the server answered decides what opens.
        crate::about_dialog::open(format!("{}/latest", underpass_version::RELEASES_URL));
    }
}

fn ask(hwnd: HWND, text: &str) -> bool {
    let (body, title) = (wide(text), wide(TITLE));
    // SAFETY: both strings are NUL-terminated and outlive the call; no
    // reference into the state is held across the box's message loop.
    unsafe {
        crate::theme::message_box(hwnd, PCWSTR(body.as_ptr()), PCWSTR(title.as_ptr()), MB_YESNO | MB_ICONINFORMATION)
            == IDYES
    }
}

/// Turn the weekly check on, after saying what it sends, or off.
pub(super) fn toggle_weekly(hwnd: HWND, st: St) {
    // SAFETY: a flag copied out under St's invariant.
    let on = unsafe { !(*st.0).model.updates.weekly };
    if on && !ask(hwnd, WEEKLY_NOTE) {
        return;
    }
    // SAFETY: St's invariant; a write and a send, after the box has closed.
    unsafe {
        (*st.0).model.updates.weekly = on;
        let _ = (*st.0).tx.send(Command::SetWeeklyUpdateCheck(on));
    }
}

/// Bring the Help menu in step as it opens.
pub(super) fn sync_menu(menu: HMENU, st: St) {
    // SAFETY: flags copied out under St's invariant; the labels are static
    // `w!` literals, and a stale menu handle makes the calls fail.
    unsafe {
        let (weekly, checking) = ((*st.0).model.updates.weekly, (*st.0).model.updates.checking);
        let label = if checking { w!("Checking for updates…") } else { w!("Check for &updates…") };
        let state = if checking { MF_GRAYED } else { MF_ENABLED };
        let id = IDM_HELP_UPDATE as u32;
        let _ = ModifyMenuW(menu, id, MF_BYCOMMAND | MF_STRING | state, id as usize, label);
        let tick = if weekly { MF_CHECKED } else { MF_UNCHECKED };
        let _ = CheckMenuItem(menu, IDM_HELP_UPDATE_WEEKLY as u32, tick.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_version_offers_the_download_page() {
        let (text, offer) = answer_text(&UpdateStatus::Available("2999.1.1.0".into()));
        assert!(offer && text.contains("2999.1.1.0") && text.contains(underpass_version::VERSION));
        for status in [UpdateStatus::UpToDate, UpdateStatus::NoRelease, UpdateStatus::Failed("io: x".into())] {
            assert!(!answer_text(&status).1);
        }
    }
}
