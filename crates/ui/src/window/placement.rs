//! Where the window was, so the next start puts it back there (FR-55).
//!
//! The window sends its placement to the engine, which stores it, shortly
//! after it was moved or sized. Waiting for the exit would lose it when
//! signing out of Windows ends the program.

use super::{dpi_of, scale, St, MIN_HEIGHT, MIN_WIDTH, TIMER_PLACEMENT};
use crate::model::Command;
use underpass_model::WindowPlacement;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;

/// How long the window must rest before its placement is saved.
const SETTLE_MS: u32 = 500;
/// How much of the title bar must stay on the screen, in logical pixels.
const GRIP_WIDTH: i32 = 120;
const GRIP_HEIGHT: i32 = 40;
/// Windows' invisible sizing borders, which may lie outside the work area.
const BORDER: i32 = 8;

/// Fit a saved placement to a screen's work area: x, y, width and height.
/// `lost` is for a window whose own screen is gone, which is centred.
fn fit(saved: &WindowPlacement, work: RECT, dpi: i32, lost: bool) -> (i32, i32, i32, i32) {
    let size = |saved_px: i32, min: i32, room: i32| {
        let px = i64::from(saved_px) * i64::from(dpi) / i64::from(saved.dpi.max(96));
        let most = room + 2 * scale(BORDER, dpi);
        (px.min(i64::from(most)) as i32).max(scale(min, dpi).min(most))
    };
    let (room_w, room_h) = (work.right - work.left, work.bottom - work.top);
    let width = size(saved.width, MIN_WIDTH, room_w);
    let height = size(saved.height, MIN_HEIGHT, room_h);
    if lost {
        return (work.left + (room_w - width) / 2, work.top + ((room_h - height) / 2).max(0), width, height);
    }
    let grip = scale(GRIP_WIDTH, dpi);
    let x = saved.x.max(work.left - width + grip).min(work.right - grip);
    let y = saved.y.min(work.bottom - scale(GRIP_HEIGHT, dpi)).max(work.top);
    (x, y, width, height)
}

fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `info` is a local MONITORINFO with its cbSize set; a stale
    // monitor handle makes the call fail.
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then_some(info)
}

/// Where to create the window for a saved placement, on the screens there
/// are now. `None` leaves it to Windows.
pub(super) fn restored(saved: &WindowPlacement) -> Option<(i32, i32, i32, i32)> {
    let rect = RECT {
        left: saved.x,
        top: saved.y,
        right: saved.x.saturating_add(saved.width),
        bottom: saved.y.saturating_add(saved.height),
    };
    // SAFETY: reads a local rectangle.
    let own = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
    let lost = own.is_invalid();
    // SAFETY: as above.
    let monitor = if lost { unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTOPRIMARY) } } else { own };
    let info = monitor_info(monitor)?;
    let (mut dpi, mut dpi_y) = (96u32, 96u32);
    // SAFETY: writes two local integers.
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) }.ok()?;
    Some(fit(saved, info.rcWork, dpi.max(96) as i32, lost))
}

/// Where the window is now: its unmaximised rectangle, and whether it is, or
/// comes back, maximised.
pub(super) fn current(hwnd: HWND, st: St) -> Option<WindowPlacement> {
    let mut placement = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: `placement` is a local WINDOWPLACEMENT with its length set; the
    // others are queries by handle. `st` is live on the UI thread (St's
    // invariant), and its flag is copied out.
    let (maximised, monitor) = unsafe {
        GetWindowPlacement(hwnd, &mut placement).ok()?;
        let comes_back = IsIconic(hwnd).as_bool() && placement.flags.contains(WPF_RESTORETOMAXIMIZED);
        let not_shown_yet = (*st.0).show_maximised && !IsWindowVisible(hwnd).as_bool();
        (
            IsZoomed(hwnd).as_bool() || comes_back || not_shown_yet,
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
        )
    };
    let info = monitor_info(monitor)?;
    let rect = placement.rcNormalPosition;
    Some(WindowPlacement {
        // It is given relative to the work area, which a taskbar at the top
        // or left moves away from the screen's corner.
        x: rect.left + info.rcWork.left - info.rcMonitor.left,
        y: rect.top + info.rcWork.top - info.rcMonitor.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
        dpi: dpi_of(hwnd),
        maximised,
    })
}

/// The window moved or changed size: save its placement once it rests.
pub(super) fn changed(hwnd: HWND) {
    // SAFETY: starts, or restarts, a timer of this window by id.
    unsafe { SetTimer(hwnd, TIMER_PLACEMENT, SETTLE_MS, None) };
}

/// Send the placement to be stored, if it is not the one last stored.
pub(super) fn save(hwnd: HWND, st: St) {
    // SAFETY: stops a timer of this window by id.
    let _ = unsafe { KillTimer(hwnd, TIMER_PLACEMENT) };
    let Some(now) = current(hwnd, st) else {
        return;
    };
    // SAFETY: `st` is live on the UI thread (St's invariant); a field update
    // and a channel send, which re-enter nothing.
    unsafe {
        if (*st.0).placement != Some(now) {
            (*st.0).placement = Some(now);
            let _ = (*st.0).tx.send(Command::SetWindowPlacement(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    fn at(x: i32, y: i32, width: i32, height: i32) -> WindowPlacement {
        WindowPlacement { x, y, width, height, dpi: 96, maximised: false }
    }

    #[test]
    fn a_window_that_fits_goes_back_exactly() {
        assert_eq!(fit(&at(300, 200, 1000, 700), WORK, 96, false), (300, 200, 1000, 700));
        // Flush left, its invisible border is off the screen.
        assert_eq!(fit(&at(-7, 0, 967, 1047), WORK, 96, false), (-7, 0, 967, 1047));
    }

    #[test]
    fn the_title_bar_stays_within_reach() {
        assert_eq!(fit(&at(1900, 1035, 1000, 700), WORK, 96, false), (1800, 1000, 1000, 700));
        assert_eq!(fit(&at(-990, -300, 1000, 700), WORK, 96, false), (-880, 0, 1000, 700));
    }

    #[test]
    fn it_fits_a_smaller_screen_and_other_scaling() {
        let small = RECT { left: 0, top: 0, right: 1366, bottom: 728 };
        assert_eq!(fit(&at(0, 0, 2400, 1300), small, 96, false), (0, 0, 1382, 744));
        assert_eq!(fit(&at(10, 10, 1000, 600), WORK, 144, false), (10, 10, 1500, 900));
        // Never under the smallest size the window allows.
        assert_eq!(fit(&at(10, 10, 5, 5), WORK, 96, false), (10, 10, MIN_WIDTH, MIN_HEIGHT));
    }

    #[test]
    fn a_window_whose_screen_is_gone_is_centred() {
        assert_eq!(fit(&at(5000, 300, 1000, 700), WORK, 96, true), (460, 170, 1000, 700));
    }
}
