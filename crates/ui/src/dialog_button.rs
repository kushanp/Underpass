//! Shared painting for the native buttons in modal dialogs.

use crate::icons::{self, Icon};
use crate::theme::{self, theme_brush, win_color};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        Controls::{BST_CHECKED, WM_MOUSELEAVE},
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{
            GetFocus, IsWindowEnabled, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

pub(crate) fn install(
    control: HWND,
    icon: Option<&'static Icon>,
) -> windows::core::Result<()> {
    install_with_accent(control, icon, false)
}

pub(crate) fn install_with_accent(
    control: HWND,
    icon: Option<&'static Icon>,
    accent: bool,
) -> windows::core::Result<()> {
    let icon = icon.map_or(0, |icon| icon as *const Icon as usize);
    // SAFETY: `button_proc` has the SUBCLASSPROC signature, and its reference
    // data is null or a `&'static Icon`, which `button_proc` reads back.
    unsafe { SetWindowSubclass(control, Some(button_proc), 1 + usize::from(accent), icon) }.ok()
}

/// Paint the button without replacing its native input and accessibility.
///
/// # Safety
///
/// Called by Windows for a button subclassed in `install`, with a message's
/// genuine parameters and the reference data `install` gave it.
unsafe extern "system" fn button_proc(
    control: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    icon: usize,
) -> LRESULT {
    // SAFETY: `install` passes 0 or a `&'static Icon` as the reference
    // data, so the pointer is null or valid forever.
    let icon = unsafe { (icon as *const Icon).as_ref() };
    // SAFETY: reads the control's style; a stale handle returns 0.
    let style = unsafe { GetWindowLongPtrW(control, GWL_STYLE) } as i32 & BS_TYPEMASK;
    if style != BS_AUTOCHECKBOX || theme::dark_theme() {
        match msg {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                // SAFETY: BeginPaint fills the local PAINTSTRUCT that EndPaint
                // then reads, and they are paired on the same control.
                let dc = unsafe { BeginPaint(control, &mut paint) };
                draw_button(control, dc, style, icon, id == 2);
                // SAFETY: as above.
                let _ = unsafe { EndPaint(control, &paint) };
                return LRESULT(0);
            }
            WM_PRINTCLIENT => {
                draw_button(control, HDC(w.0 as *mut _), style, icon, id == 2);
                return LRESULT(0);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: control,
                    ..Default::default()
                };
                // SAFETY: the TRACKMOUSEEVENT is a local with cbSize set.
                let _ = unsafe { TrackMouseEvent(&mut track) };
            }
            _ => {}
        }
    }
    if msg == WM_NCDESTROY {
        // SAFETY: removes the subclass this proc was installed as, by id.
        let _ = unsafe { RemoveWindowSubclass(control, Some(button_proc), id) };
    }
    // SAFETY: passes this message's own parameters on unchanged.
    let result = unsafe { DefSubclassProc(control, msg, w, l) };
    if matches!(
        msg,
        WM_MOUSEMOVE
            | WM_MOUSELEAVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_KEYDOWN
            | WM_KEYUP
            | WM_CAPTURECHANGED
            | WM_SETFOCUS
            | WM_KILLFOCUS
            | WM_ENABLE
            | WM_THEMECHANGED
            | WM_UPDATEUISTATE
            | WM_SETTEXT
            | WM_SETFONT
            | BM_CLICK
            | BM_SETCHECK
            | BM_SETSTATE
            | BM_SETSTYLE
    ) {
        // SAFETY: invalidates the whole control; no pointers.
        let _ = unsafe { InvalidateRect(control, None, false) };
    }
    result
}

fn draw_button(control: HWND, dc: HDC, style: i32, icon: Option<&Icon>, accent: bool) {
    // SAFETY: saves the DC's state, restored by RestoreDC at the end.
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 {
        return;
    }
    let mut rect = RECT::default();
    let mut cursor = POINT::default();
    // SAFETY: queries on the control and the cursor, writing only into the
    // local RECT and POINT; the messages take no pointers. A stale handle
    // makes them fail, not misbehave.
    let (dpi, disabled, pressed, under_cursor, cues, font) = unsafe {
        let dpi = GetDpiForWindow(control).max(96) as i32;
        let _ = GetClientRect(control, &mut rect);
        let disabled = !IsWindowEnabled(control).as_bool();
        let pressed =
            SendMessageW(control, BM_GETSTATE, WPARAM(0), LPARAM(0)).0 as u32 & BST_PUSHED != 0;
        let under_cursor = !disabled
            && !pressed
            && GetCursorPos(&mut cursor).is_ok()
            && WindowFromPoint(cursor) == control;
        let cues = SendMessageW(control, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)).0 as u32;
        let font = SendMessageW(control, WM_GETFONT, WPARAM(0), LPARAM(0));
        (dpi, disabled, pressed, under_cursor, cues, font)
    };
    let scale = |value| value * dpi / 96;
    let middle = (rect.top + rect.bottom) / 2;
    let highlighted = !disabled && (pressed || under_cursor);
    let mut flags = DT_SINGLELINE | DT_VCENTER;
    if cues & UISF_HIDEACCEL != 0 {
        flags |= DT_HIDEPREFIX;
    }
    let mut measured = RECT::default();
    // SAFETY: the font WM_GETFONT returned belongs to the control and is
    // only selected into the DC, which RestoreDC deselects at the end. The
    // label buffer holds the text length plus one, as GetWindowTextW needs
    // for the text and its NUL, and DrawTextW gets the slice with its length.
    let mut label = unsafe {
        if font.0 != 0 {
            SelectObject(dc, HGDIOBJ(font.0 as *mut _));
        }
        SetBkMode(dc, TRANSPARENT);
        let mut label = vec![0; GetWindowTextLengthW(control).max(0) as usize + 1];
        let len = GetWindowTextW(control, &mut label).max(0) as usize;
        label.truncate(len);
        DrawTextW(dc, &mut label, &mut measured, flags | DT_CALCRECT);
        label
    };

    let (mut text_rect, focus_rect) = if style == BS_AUTOCHECKBOX {
        // SAFETY: fills a local RECT on the DC being painted.
        unsafe { FillRect(dc, &rect, theme_brush(dc, COLOR_BTNFACE)) };
        let size = scale(15);
        let mark = RECT {
            left: rect.left,
            top: middle - size / 2,
            right: rect.left + size,
            bottom: middle - size / 2 + size,
        };
        // SAFETY: BM_GETCHECK takes no pointers.
        let checked = unsafe { SendMessageW(control, BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0
            == BST_CHECKED.0 as isize;
        let background = if checked {
            COLOR_HIGHLIGHT
        } else {
            COLOR_WINDOW
        };
        fill_outline(dc, &mark, background, highlighted);
        if checked {
            let icon_size = scale(13);
            icons::draw(
                dc,
                icons::CHECK,
                mark.left + (size - icon_size) / 2,
                mark.top + (size - icon_size) / 2,
                icon_size,
                win_color(COLOR_HIGHLIGHTTEXT),
            );
        }
        let text = RECT {
            left: mark.right + scale(6),
            ..rect
        };
        let focus = RECT {
            left: text.left - scale(2),
            right: text.left + measured.right + scale(2),
            top: middle - measured.bottom / 2 - scale(1),
            bottom: middle + (measured.bottom + 1) / 2 + scale(1),
        };
        // SAFETY: sets a colour on the DC being painted, restored by RestoreDC.
        unsafe { SetTextColor(dc, win_color(COLOR_WINDOWTEXT)) };
        (text, focus)
    } else {
        let background = if (pressed || accent) && !disabled {
            COLOR_HIGHLIGHT
        } else if highlighted || disabled {
            COLOR_BTNFACE
        } else {
            COLOR_WINDOW
        };
        let color = win_color(if disabled {
            COLOR_GRAYTEXT
        } else if pressed || accent {
            COLOR_HIGHLIGHTTEXT
        } else {
            COLOR_WINDOWTEXT
        });
        fill_outline(
            dc,
            &rect,
            background,
            highlighted || style == BS_DEFPUSHBUTTON,
        );
        let size = scale(16);
        let icon_width = if icon.is_some() { size + scale(5) } else { 0 };
        let left = rect.left + (rect.right - rect.left - icon_width - measured.right) / 2;
        if let Some(&icon) = icon {
            icons::draw(dc, icon, left, middle - size / 2, size, color);
        }
        // SAFETY: sets a colour on the DC being painted, restored by RestoreDC.
        unsafe { SetTextColor(dc, color) };
        let text = RECT {
            left: left + icon_width,
            ..rect
        };
        let mut focus = rect;
        // SAFETY: adjusts a local RECT in place.
        let _ = unsafe { InflateRect(&mut focus, -scale(3), -scale(3)) };
        (text, focus)
    };
    // SAFETY: DrawTextW gets the label slice with its length and local RECTs;
    // RestoreDC undoes the font, mode and colours set on the DC since SaveDC.
    unsafe {
        DrawTextW(dc, &mut label, &mut text_rect, flags);
        if GetFocus() == control && (accent || cues & UISF_HIDEFOCUS == 0) {
            let _ = DrawFocusRect(dc, &focus_rect);
        }
        let _ = RestoreDC(dc, saved);
    }
}

fn fill_outline(dc: HDC, rect: &RECT, background: SYS_COLOR_INDEX, highlighted: bool) {
    let border = if highlighted {
        COLOR_HIGHLIGHT
    } else {
        COLOR_BTNSHADOW
    };
    // SAFETY: fills and frames a RECT the caller lends on the DC being
    // painted; a stale DC makes the calls fail.
    unsafe {
        FillRect(dc, rect, theme_brush(dc, background));
        FrameRect(dc, rect, theme_brush(dc, border));
    }
}
