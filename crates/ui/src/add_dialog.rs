//! Review torrent metadata and choose a destination before adding it.

use underpass_core::{FilePriority, TorrentPriority};
use underpass_model::command::{PreparedTorrent, TorrentPreview};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreatePen,
            CreateSolidBrush, DeleteDC, DeleteObject, DrawFrameControl, FillRect, FrameRect, GetDC,
            InvalidateRect, Polyline, ReleaseDC, SelectObject, COLOR_BTNFACE, COLOR_WINDOW,
            COLOR_WINDOWTEXT, DFCS_BUTTON3STATE, DFCS_BUTTONCHECK, DFCS_CHECKED, DFCS_STATE,
            DFC_BUTTON, HBRUSH, HDC, HGDIOBJ, PS_SOLID,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::*,
            HiDpi::{GetDpiForWindow, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::{
                EnableWindow, SetActiveWindow, SetFocus, VK_LEFT, VK_RIGHT, VK_SPACE,
            },
            WindowsAndMessaging::*,
        },
    },
};

use crate::{
    dialog,
    file_tree::{CheckState, FileSelection},
    model::TorrentRow,
    theme,
};

const DESTINATION: i32 = 100;
const BROWSE: i32 = 101;
const START: i32 = 102;
const INFO: i32 = 103;
const FILTER: i32 = 104;
const FILES: i32 = 105;
const STATUS: i32 = 106;
const DIRECTORY_ERROR: i32 = 112;
const SELECT_ALL: i32 = 107;
const SELECT_NONE: i32 = 108;
const PRIORITY: i32 = 109;
const PRIORITY_LABEL: i32 = 110;
const TORRENT_PRIORITY: i32 = 111;
const PREVIEW_TIMER: usize = 1;

pub(crate) struct ReviewedTorrent {
    pub prepared: PreparedTorrent,
    pub directory: String,
    pub start: bool,
    pub priorities: Vec<FilePriority>,
    pub priority: TorrentPriority,
}

struct State {
    preview: TorrentPreview,
    /// The folder the dialog opened with.
    suggested: String,
    prepared: Option<PreparedTorrent>,
    files: FileSelection,
    updating_rows: bool,
    images: Option<[ImageList; 2]>,
    accepted: Option<ReviewedTorrent>,
}

/// Run the dialog over `owner` until the user adds the torrent or cancels.
pub(crate) fn show(
    owner: HWND,
    directory: &str,
    preview: TorrentPreview,
    waiting: &str,
) -> windows::core::Result<Option<ReviewedTorrent>> {
    let mut state = State {
        preview,
        suggested: directory.to_string(),
        prepared: None,
        files: FileSelection::default(),
        updating_rows: false,
        images: None,
        accepted: None,
    };
    let class = w!("UnderpassAddDialog");
    // SAFETY: the structures passed are locals that outlive the calls, the
    // class name is a `w!` literal, and `proc` is this class's real window
    // procedure. The window is created with null create parameters, so `proc`
    // finds no state until it is installed below.
    let (module, dpi, owner_rect) = unsafe {
        let module = GetModuleHandleW(None)?;
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES,
        })
        .ok()?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        });
        let dpi = GetDpiForWindow(owner).max(96);
        let mut owner_rect = RECT::default();
        GetWindowRect(owner, &mut owner_rect)?;
        (module, dpi, owner_rect)
    };
    let scale = |value| value * dpi as i32 / 96;
    let mut bounds = RECT {
        right: scale(840),
        bottom: scale(448),
        ..Default::default()
    };
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let edge = WS_EX_DLGMODALFRAME;
    // SAFETY: `bounds` is a local the call adjusts in place; the window is
    // made with this module's registered class and no create parameters.
    let hwnd = unsafe {
        windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi(&mut bounds, style, false, edge, dpi)?;
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        CreateWindowExW(
            edge,
            class,
            w!("Add torrent"),
            style,
            owner_rect.left + (owner_rect.right - owner_rect.left - width) / 2,
            owner_rect.top + (owner_rect.bottom - owner_rect.top - height) / 2,
            width,
            height,
            owner,
            None,
            module,
            None,
        )?
    };
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: `metrics` is a NONCLIENTMETRICSW whose `cbSize` is the size
    // passed, so the call writes inside it; the font made from it is deleted
    // at the end of `show`.
    let font = unsafe {
        if SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&raw mut metrics).cast()),
            0,
            dpi,
        )
        .is_ok()
        {
            CreateFontIndirectW(&metrics.lfMessageFont)
        } else {
            Default::default()
        }
    };
    let waiting = dialog::wide(&format!("{waiting}\r\nWaiting for file sizes"));
    let directory = dialog::wide(directory);
    let tab = WS_TABSTOP;
    let edit = tab | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
    let list = tab
        | WS_BORDER
        | WINDOW_STYLE(LVS_REPORT | LVS_OWNERDATA | LVS_NOSORTHEADER | LVS_SHAREIMAGELISTS);
    let plain = WINDOW_STYLE(0);
    let children = [
        (0, w!("STATIC"), w!("Save to"), plain, 16, 17, 310, 20),
        (
            DESTINATION,
            w!("EDIT"),
            PCWSTR(directory.as_ptr()),
            edit,
            16,
            42,
            235,
            25,
        ),
        (BROWSE, w!("BUTTON"), w!("Browse…"), tab, 259, 42, 76, 25),
        (
            START,
            w!("BUTTON"),
            w!("Start torrent"),
            tab | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            16,
            82,
            319,
            26,
        ),
        (
            0,
            w!("STATIC"),
            w!("Torrent priority"),
            plain,
            16,
            115,
            114,
            20,
        ),
        (
            TORRENT_PRIORITY,
            w!("COMBOBOX"),
            w!(""),
            tab | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            135,
            110,
            116,
            100,
        ),
        (
            0,
            w!("STATIC"),
            w!("Torrent information"),
            plain,
            16,
            156,
            319,
            20,
        ),
        (DIRECTORY_ERROR, w!("STATIC"), w!(""), plain, 16, 380, 319, 22),
        (INFO, w!("STATIC"), w!(""), plain, 16, 182, 319, 192),
        (
            SELECT_ALL,
            w!("BUTTON"),
            w!("Select All"),
            tab,
            355,
            12,
            84,
            25,
        ),
        (
            SELECT_NONE,
            w!("BUTTON"),
            w!("Select None"),
            tab,
            447,
            12,
            94,
            25,
        ),
        (FILTER, w!("EDIT"), w!(""), edit, 620, 12, 204, 25),
        (FILES, WC_LISTVIEWW, w!(""), list, 355, 42, 469, 285),
        (
            STATUS,
            w!("STATIC"),
            PCWSTR(waiting.as_ptr()),
            plain,
            355,
            334,
            469,
            42,
        ),
        (
            PRIORITY_LABEL,
            w!("STATIC"),
            w!("Priority"),
            plain,
            618,
            383,
            84,
            20,
        ),
        (
            PRIORITY,
            w!("COMBOBOX"),
            w!(""),
            tab | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            702,
            378,
            122,
            120,
        ),
        (
            IDOK.0,
            w!("BUTTON"),
            w!("Add torrent"),
            tab | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            610,
            409,
            112,
            27,
        ),
        (
            IDCANCEL.0,
            w!("BUTTON"),
            w!("Cancel"),
            tab,
            730,
            409,
            94,
            27,
        ),
    ];
    let result = (|| {
        // SAFETY: every text pointer is a `w!` literal or one of the
        // NUL-terminated buffers `waiting`, `directory` and `label`, all
        // alive across the calls that read them; LVM_INSERTCOLUMNW gets a
        // pointer to a local LVCOLUMNW. The rest are calls on this dialog's
        // own controls, where a stale handle makes them fail, not misbehave.
        let list = unsafe {
            for (id, class, title, style, x, y, width, height) in children {
                let child = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    title,
                    WS_CHILD | WS_VISIBLE | style,
                    scale(x),
                    scale(y),
                    scale(width),
                    scale(height),
                    hwnd,
                    HMENU(id as *mut _),
                    module,
                    None,
                )?;
                if !font.is_invalid() {
                    SendMessageW(child, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
                }
            }
            let filter = GetDlgItem(hwnd, FILTER)?;
            SendMessageW(
                filter,
                EM_SETCUEBANNER,
                WPARAM(0),
                LPARAM(w!("Filter files…").0 as isize),
            );
            let start = GetDlgItem(hwnd, START)?;
            SendMessageW(
                start,
                BM_SETCHECK,
                WPARAM(BST_CHECKED.0 as usize),
                LPARAM(0),
            );
            let list = GetDlgItem(hwnd, FILES)?;
            SendMessageW(
                list,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                WPARAM(0),
                LPARAM((LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_CHECKBOXES) as isize),
            );
            SendMessageW(
                list,
                LVM_SETCALLBACKMASK,
                WPARAM(LVIS_STATEIMAGEMASK.0 as usize),
                LPARAM(0),
            );
            for (index, title, width, format) in [
                (0, w!("Name"), 261, LVCFMT_LEFT),
                (1, w!("Size"), 72, LVCFMT_RIGHT),
                (2, w!("Priority"), 113, LVCFMT_LEFT),
            ] {
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                    pszText: windows::core::PWSTR(title.0.cast_mut()),
                    cx: scale(width),
                    fmt: format,
                    ..Default::default()
                };
                SendMessageW(
                    list,
                    LVM_INSERTCOLUMNW,
                    WPARAM(index),
                    LPARAM((&raw const column) as isize),
                );
            }
            let priority = GetDlgItem(hwnd, PRIORITY)?;
            for level in FilePriority::ALL {
                let label = dialog::wide(level.as_str());
                SendMessageW(
                    priority,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(label.as_ptr() as isize),
                );
            }
            let torrent_priority = GetDlgItem(hwnd, TORRENT_PRIORITY)?;
            for (index, level) in TorrentPriority::ALL.into_iter().enumerate() {
                let label = dialog::wide(level.as_str());
                SendMessageW(
                    torrent_priority,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(label.as_ptr() as isize),
                );
                if level == TorrentPriority::Normal {
                    SendMessageW(torrent_priority, CB_SETCURSEL, WPARAM(index), LPARAM(0));
                }
            }
            for id in [IDOK.0, FILTER, SELECT_ALL, SELECT_NONE, PRIORITY] {
                let _ = EnableWindow(GetDlgItem(hwnd, id)?, false);
            }
            list
        };
        // SAFETY: `state` lives until `show` returns, and the window is
        // destroyed before that, so the pointer `proc` reads from the user
        // data never outlives it. From here on the state is reached only
        // through that one pointer, until the window is gone.
        let state = &raw mut state;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            theme_controls(hwnd);
            refresh_images(list, state)?;
            if SetTimer(hwnd, PREVIEW_TIMER, 150, None) == 0 {
                return Err(windows::core::Error::from_win32());
            }
            read_preview(hwnd, state);
        }
        // SAFETY: calls on the owner and on this dialog's own window; the
        // nested loop returns once the dialog's window is gone.
        unsafe {
            let _ = EnableWindow(owner, false);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetFocus(GetDlgItem(hwnd, DESTINATION)?);
            dialog::run_nested_loop(hwnd);
        }
        // SAFETY: the nested loop has ended, so no message is being handled
        // and nothing else holds a reference into the state; it is read
        // through the same pointer the window uses.
        Ok(unsafe { (*state).accepted.take() })
    })();
    // SAFETY: destroying the dialog's own window before `state` goes out of
    // scope, re-enabling the owner, and deleting the font no control is left
    // to use.
    unsafe {
        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        let _ = EnableWindow(owner, true);
        let _ = SetActiveWindow(owner);
        if !font.is_invalid() {
            let _ = DeleteObject(font);
        }
    }
    result
}

struct ImageList {
    handle: HIMAGELIST,
}

impl Drop for ImageList {
    fn drop(&mut self) {
        // SAFETY: the image list was created by `make_images` and is owned
        // by this value alone; a list view only borrows it (it is made with
        // LVS_SHAREIMAGELISTS).
        unsafe {
            let _ = ImageList_Destroy(self.handle);
        }
    }
}

/// Draw the check and branch images for the current DPI and theme and hand
/// them to the list view, keeping them in the dialog's state.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn refresh_images(list: HWND, state: *mut State) -> windows::core::Result<()> {
    // SAFETY: a DPI query on the list; a stale handle gives 0.
    let size = 16 * unsafe { GetDpiForWindow(list) }.max(96) as i32 / 96;
    let checks = make_images(list, size, true)?;
    let branches = make_images(list, size, false)?;
    // SAFETY: the list shares these image lists (LVS_SHAREIMAGELISTS) and
    // `state` keeps them alive until it replaces or drops them. The list made
    // its own state image list for LVS_EX_CHECKBOXES; that one is destroyed
    // the first time only, when `state` holds none of ours.
    unsafe {
        let previous_checks = SendMessageW(
            list,
            LVM_SETIMAGELIST,
            WPARAM(LVSIL_STATE as usize),
            LPARAM(checks.handle.0),
        );
        SendMessageW(
            list,
            LVM_SETIMAGELIST,
            WPARAM(LVSIL_SMALL as usize),
            LPARAM(branches.handle.0),
        );
        if (*state).images.is_none() && previous_checks.0 != 0 {
            let _ = ImageList_Destroy(HIMAGELIST(previous_checks.0));
        }
        (*state).images = Some([checks, branches]);
    }
    Ok(())
}

fn make_images(list: HWND, size: i32, checks: bool) -> windows::core::Result<ImageList> {
    // SAFETY: creates a new image list, owned by the `ImageList` below.
    let images = unsafe { ImageList_Create(size, size, ILC_COLOR24 | ILC_MASK, 3, 0) };
    if images.0 == 0 {
        return Err(windows::core::Error::from_win32());
    }
    let images = ImageList { handle: images };
    let mask_color = COLORREF(0x00ff00ff);
    let dark_checks = checks && theme::dark_theme();
    // SAFETY: the list's DC is released as soon as the compatible DC and
    // bitmap are made from it; every GDI object and theme handle opened here
    // is closed at the end of this function.
    let (dc, bitmap, mask, foreground, button) = unsafe {
        let screen = GetDC(list);
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, size, size);
        let _ = ReleaseDC(list, screen);
        let mask = CreateSolidBrush(mask_color);
        let foreground = CreateSolidBrush(theme::win_color(COLOR_WINDOWTEXT));
        let button = if checks && !dark_checks {
            OpenThemeData(list, w!("Button"))
        } else {
            HTHEME::default()
        };
        (dc, bitmap, mask, foreground, button)
    };
    let result = (|| {
        if dc.is_invalid() || bitmap.is_invalid() || mask.is_invalid() || foreground.is_invalid() {
            return Err(windows::core::Error::from_win32());
        }
        let bounds = RECT {
            right: size,
            bottom: size,
            ..Default::default()
        };
        // The list view looks up these state images by their one-based index.
        for (index, state) in [
            CheckState::Unchecked,
            CheckState::Checked,
            CheckState::Mixed,
        ]
        .into_iter()
        .enumerate()
        {
            // SAFETY: the bitmap is selected into the memory DC only while
            // it is painted, and selected back out before the image list
            // copies it; the rectangles are locals that outlive the calls.
            unsafe {
                let old = SelectObject(dc, HGDIOBJ(bitmap.0));
                FillRect(dc, &bounds, mask);
                let painted = if dark_checks {
                    draw_dark_check(dc, size, state, foreground)
                } else if checks {
                    let states = [
                        CBS_UNCHECKEDNORMAL.0,
                        CBS_CHECKEDNORMAL.0,
                        CBS_MIXEDNORMAL.0,
                    ];
                    let mut box_rect = RECT {
                        left: 1,
                        top: 1,
                        right: size - 1,
                        bottom: size - 1,
                    };
                    if button.0 == 0
                        || DrawThemeBackground(
                            button,
                            dc,
                            BP_CHECKBOX.0,
                            states[index],
                            &box_rect,
                            None,
                        )
                        .is_err()
                    {
                        let flags = match index {
                            0 => DFCS_BUTTONCHECK,
                            1 => DFCS_STATE(DFCS_BUTTONCHECK.0 | DFCS_CHECKED.0),
                            _ => DFCS_STATE(DFCS_BUTTON3STATE.0 | DFCS_CHECKED.0),
                        };
                        let _ = DrawFrameControl(dc, &mut box_rect, DFC_BUTTON, flags);
                    }
                    Ok(())
                } else if index != 0 {
                    // The open branch shows a minus, the closed branch a plus.
                    let lo = size / 4;
                    let hi = size - lo;
                    let mid = size / 2;
                    let line = (size / 12).max(1);
                    let horizontal = RECT {
                        left: lo,
                        top: mid,
                        right: hi,
                        bottom: mid + line,
                    };
                    FillRect(dc, &horizontal, foreground);
                    if index == 1 {
                        let vertical = RECT {
                            left: mid,
                            top: lo,
                            right: mid + line,
                            bottom: hi,
                        };
                        FillRect(dc, &vertical, foreground);
                    }
                    Ok(())
                } else {
                    Ok(())
                };
                // Detach the bitmap before the image list copies it and builds its mask.
                SelectObject(dc, old);
                painted?;
                if ImageList_AddMasked(images.handle, bitmap, mask_color) < 0 {
                    return Err(windows::core::Error::from_win32());
                }
            }
        }
        Ok(())
    })();
    // SAFETY: the objects were made above, and the bitmap is no longer
    // selected into the DC; the image list keeps its own copies.
    unsafe {
        if button.0 != 0 {
            let _ = CloseThemeData(button);
        }
        let _ = DeleteObject(foreground);
        let _ = DeleteObject(mask);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(dc);
    }
    result.map(|()| images)
}

fn draw_dark_check(
    dc: HDC,
    size: i32,
    state: CheckState,
    foreground: HBRUSH,
) -> windows::core::Result<()> {
    let inset = (size / 12).max(1);
    let bounds = RECT {
        left: inset,
        top: inset,
        right: size - inset,
        bottom: size - inset,
    };
    if state == CheckState::Unchecked {
        // SAFETY: draws on the caller's DC with its brush; `bounds` is a
        // local.
        unsafe { FrameRect(dc, &bounds, foreground) };
        return Ok(());
    }
    // Use a solid light box so the dark mark stays legible over any row color.
    // SAFETY: draws on the caller's DC with its brush; `bounds` is a local.
    unsafe { FillRect(dc, &bounds, foreground) };
    let thickness = (size / 8).max(2);
    // SAFETY: creates a pen, deleted below once it is selected back out.
    let pen = unsafe { CreatePen(PS_SOLID, thickness, theme::win_color(COLOR_WINDOW)) };
    if pen.is_invalid() {
        return Err(windows::core::Error::from_win32());
    }
    let middle = size / 2;
    let left = POINT {
        x: size * 5 / 16,
        y: middle,
    };
    let right = size - left.x;
    // SAFETY: the pen made above is selected into the DC only for the
    // Polyline, then the previous object is restored before the pen is
    // deleted; the point arrays are locals that outlive the call.
    unsafe {
        let previous = SelectObject(dc, HGDIOBJ(pen.0));
        let drawn = if state == CheckState::Checked {
            Polyline(
                dc,
                &[
                    left,
                    POINT {
                        x: size * 7 / 16,
                        y: size * 10 / 16,
                    },
                    POINT {
                        x: right,
                        y: size * 6 / 16,
                    },
                ],
            )
        } else {
            Polyline(
                dc,
                &[
                    left,
                    POINT {
                        x: right,
                        y: middle,
                    },
                ],
            )
        };
        SelectObject(dc, previous);
        let _ = DeleteObject(pen);
        drawn.ok()
    }
}

fn theme_controls(hwnd: HWND) {
    // SAFETY: themes this dialog's own window and children, then sets the
    // list's colours with messages that take plain values.
    unsafe {
        theme::theme_dialog(hwnd);
        if let Ok(list) = GetDlgItem(hwnd, FILES) {
            let background = LPARAM(theme::win_color(COLOR_WINDOW).0 as isize);
            SendMessageW(list, LVM_SETBKCOLOR, WPARAM(0), background);
            SendMessageW(list, LVM_SETTEXTBKCOLOR, WPARAM(0), background);
            SendMessageW(
                list,
                LVM_SETTEXTCOLOR,
                WPARAM(0),
                LPARAM(theme::win_color(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT).0 as isize),
            );
        }
    }
}

fn set_text(hwnd: HWND, id: i32, text: &str) {
    // SAFETY: `text` is NUL-terminated and outlives the call, which sets the
    // text of one of the dialog's own controls.
    unsafe {
        if let Ok(control) = GetDlgItem(hwnd, id) {
            let text = dialog::wide(text);
            let _ = SetWindowTextW(control, PCWSTR(text.as_ptr()));
        }
    }
}

fn read_text(hwnd: HWND, id: i32) -> String {
    // SAFETY: the buffer holds the text's length plus one unit for the NUL,
    // and GetWindowTextW writes at most that many and returns how many it
    // wrote.
    unsafe {
        let Ok(control) = GetDlgItem(hwnd, id) else {
            return String::new();
        };
        let mut buffer = vec![0; GetWindowTextLengthW(control) as usize + 1];
        let length = GetWindowTextW(control, &mut buffer) as usize;
        String::from_utf16_lossy(&buffer[..length])
    }
}

/// Fill the dialog in from the preview once the engine has read the torrent.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn read_preview(hwnd: HWND, state: *mut State) {
    // SAFETY: `state` is live per this function's contract; the result is
    // taken out by value.
    let Some(result) = (unsafe { (*state).preview.result() }) else {
        return;
    };
    // SAFETY: stops this dialog's own timer.
    let _ = unsafe { KillTimer(hwnd, PREVIEW_TIMER) };
    let prepared = match result {
        Ok(prepared) => prepared,
        Err(error) => {
            set_text(hwnd, INFO, &error);
            set_text(hwnd, STATUS, "File list unavailable");
            return;
        }
    };
    let torrent = &prepared.torrent;
    // A folder rule's pick replaces the suggestion, unless the user has
    // already typed a folder of their own while the preview loaded.
    if let Some(dir) = &prepared.suggested_dir {
        // SAFETY: `state` is live per this function's contract, and the text
        // is read before the state is borrowed to compare with it.
        if read_text(hwnd, DESTINATION) == unsafe { (*state).suggested.as_str() } {
            set_text(hwnd, DESTINATION, dir);
        }
    }

    let info_hash: String = torrent
        .info_hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let title = dialog::wide(&format!("Add torrent — {}", torrent.name));
    // SAFETY: `title` is NUL-terminated and outlives the call.
    let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(title.as_ptr())) };
    set_text(
        hwnd,
        INFO,
        &format!(
            "{}\r\n\r\n{}  ·  {} files\r\n\r\nInfo hash\r\n{}",
            torrent.name,
            TorrentRow::human_bytes(torrent.total_length),
            torrent.files.len(),
            info_hash,
        ),
    );
    let files = FileSelection::new(
        (torrent.files.len() > 1).then_some(torrent.name.as_str()),
        torrent
            .files
            .iter()
            .map(|file| (file.path.components().join("/"), file.length)),
    );
    // SAFETY: `state` is live per this function's contract; plain stores, no
    // call in between.
    unsafe {
        (*state).files = files;
        (*state).prepared = Some(prepared);
    }
    // SAFETY: forwards this function's own contract, holding no reference.
    unsafe { refresh_filter(hwnd, state) };
    for id in [FILTER, IDOK.0, SELECT_ALL, SELECT_NONE] {
        // SAFETY: enables one of the dialog's own controls.
        unsafe {
            if let Ok(control) = GetDlgItem(hwnd, id) {
                let _ = EnableWindow(control, true);
            }
        }
    }
}

/// Apply the filter box's text to the file list.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn refresh_filter(hwnd: HWND, state: *mut State) {
    // SAFETY: `state` is live per this function's contract.
    if unsafe { (*state).prepared.is_none() } {
        return;
    }
    let query = read_text(hwnd, FILTER).trim().to_lowercase();
    // SAFETY: as above; the filter runs with no Win32 call inside, and the
    // contract is forwarded with no reference held.
    unsafe {
        (*state).files.filter(&query);
        refresh_rows(hwnd, state, &[], None);
    }
}

/// Give the list view the current row count and restore its selection.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn refresh_rows(hwnd: HWND, state: *mut State, selected: &[usize], focus: Option<usize>) {
    // SAFETY: `state` is live per this function's contract. Only single
    // field reads and writes go through it here, so no reference into it is
    // held when these messages re-enter `proc` with list-view notifications.
    unsafe {
        let count = (*state).files.len();
        if let Ok(list) = GetDlgItem(hwnd, FILES) {
            (*state).updating_rows = true;
            let mask = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
            set_row_state(list, usize::MAX, mask, Default::default());
            SendMessageW(
                list,
                LVM_SETITEMCOUNT,
                WPARAM(count),
                LPARAM(if focus.is_some() {
                    LVSICF_NOSCROLL as isize
                } else {
                    0
                }),
            );
            for &row in selected {
                set_row_state(list, row, LVIS_SELECTED, LVIS_SELECTED);
            }
            if let Some(row) = focus {
                set_row_state(list, row, LVIS_FOCUSED, LVIS_FOCUSED);
            }
            (*state).updating_rows = false;
        }
        refresh_priorities(hwnd, state);
    }
}

fn set_row_state(
    list: HWND,
    row: usize,
    mask: LIST_VIEW_ITEM_STATE_FLAGS,
    state: LIST_VIEW_ITEM_STATE_FLAGS,
) {
    let item = LVITEMW {
        stateMask: mask,
        state,
        ..Default::default()
    };
    // SAFETY: LVM_SETITEMSTATE reads the LVITEMW `item`, a local that
    // outlives the call.
    unsafe {
        SendMessageW(
            list,
            LVM_SETITEMSTATE,
            WPARAM(row),
            LPARAM((&raw const item) as isize),
        );
    }
}

fn next_row(list: HWND, after: usize, flags: u32) -> Option<usize> {
    // SAFETY: LVM_GETNEXTITEM takes only integers.
    let result = unsafe { SendMessageW(list, LVM_GETNEXTITEM, WPARAM(after), LPARAM(flags as isize)) };
    usize::try_from(result.0).ok()
}

fn selected_rows(list: HWND) -> impl Iterator<Item = usize> {
    let mut previous = usize::MAX;
    std::iter::from_fn(move || {
        let row = next_row(list, previous, LVNI_SELECTED)?;
        previous = row;
        Some(row)
    })
}

/// Show in the priority box the priority all selected files share, and
/// enable it only while files are selected.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn sync_priority_control(hwnd: HWND, state: *mut State) {
    // SAFETY: looks up two of the dialog's own controls.
    let (Ok(list), Ok(combo)) = (unsafe { (GetDlgItem(hwnd, FILES), GetDlgItem(hwnd, PRIORITY)) }) else {
        return;
    };
    let mut rows = selected_rows(list);
    // SAFETY: `state` is live per this function's contract. The entries
    // borrow it only while LVM_GETNEXTITEM is sent to the list, which re-enters
    // `proc` with nothing that writes to the state.
    let (first, choice) = unsafe {
        let first = rows.next().and_then(|row| (*state).files.entry(row));
        let choice = first
            .as_ref()
            .and_then(|row| row.priority)
            .filter(|&priority| {
                rows.all(|row| (*state).files.entry(row).and_then(|row| row.priority) == Some(priority))
            });
        (first.is_some(), choice)
    };
    // SAFETY: CB_SETCURSEL takes only integers, sent to the dialog's own
    // combo box, which EnableWindow also acts on.
    unsafe {
        let _ = EnableWindow(combo, first);
        SendMessageW(
            combo,
            CB_SETCURSEL,
            WPARAM(
                choice
                    .and_then(|p| FilePriority::ALL.iter().position(|&level| level == p))
                    .unwrap_or(usize::MAX),
            ),
            LPARAM(0),
        );
    }
}

/// Repaint the list and update the status line and priority box after the
/// checks or priorities changed.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn refresh_priorities(hwnd: HWND, state: *mut State) {
    // SAFETY: invalidates one of the dialog's own controls.
    unsafe {
        if let Ok(list) = GetDlgItem(hwnd, FILES) {
            let _ = InvalidateRect(list, None, true);
        }
    }
    // SAFETY: `state` is live per this function's contract; the borrow ends
    // before any Win32 call.
    let files = unsafe { &(*state).files };
    let status = files.summary();
    set_text(hwnd, STATUS, &status);
    // SAFETY: forwards this function's own contract, holding no reference.
    unsafe { sync_priority_control(hwnd, state) };
}

/// Toggle the check of one row.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn toggle_check(hwnd: HWND, state: *mut State, row: usize) {
    // SAFETY: `state` is live per this function's contract; the toggle makes
    // no Win32 call, and the contract is forwarded with no reference held.
    unsafe {
        (*state).files.toggle_checked(row);
        refresh_priorities(hwnd, state);
    }
}

/// Fold or unfold the folder in one row, keeping the selection on the same
/// files. `expand` limits it to one direction.
///
/// # Safety
///
/// `state` points to the dialog's live `State`, and no reference into it is
/// held by the caller.
unsafe fn toggle_branch(hwnd: HWND, state: *mut State, row: usize, expand: Option<bool>) {
    // SAFETY: `state` is live per this function's contract. The selected rows
    // are read from the list (which may re-enter `proc`) before the state is
    // borrowed, and no reference is held across `refresh_rows`.
    unsafe {
        if (*state).files.entry(row).is_some_and(|item| {
            item.entry.file.is_none() && expand.is_none_or(|expand| item.entry.collapsed == expand)
        }) {
            let selected = GetDlgItem(hwnd, FILES)
                .map(|list| {
                    let rows = selected_rows(list).collect::<Vec<_>>();
                    (*state).files.nodes_at_rows(&rows)
                })
                .unwrap_or_default();
            (*state).files.toggle_folder(row);
            let rows = (*state).files.rows_with_nodes(&selected);
            refresh_rows(hwnd, state, &rows, Some(row));
        }
    }
}

fn tree_hit(list: HWND, point: POINT) -> Option<(usize, LVHITTESTINFO_FLAGS)> {
    let mut hit = LVHITTESTINFO {
        pt: point,
        ..Default::default()
    };
    // SAFETY: LVM_HITTEST fills in `hit`, a local LVHITTESTINFO that
    // outlives the call.
    let row = unsafe {
        SendMessageW(
            list,
            LVM_HITTEST,
            WPARAM(0),
            LPARAM((&raw mut hit) as isize),
        )
    }
    .0;
    Some((usize::try_from(row).ok()?, hit.flags))
}

/// The dialog's window procedure.
///
/// # Safety
///
/// Called by Windows for windows of this dialog's class, with a message's
/// genuine parameters. The user data is null or the `State` that `show` put
/// there, which outlives the window.
unsafe extern "system" fn proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: reads this window's user data, which `show` sets.
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut State;
    if state.is_null() {
        // SAFETY: passes this message's own parameters on unchanged.
        return unsafe { DefWindowProcW(hwnd, message, w, l) };
    }
    // From here `state` is the live `State` `show` installed: it is
    // destroyed only after this window is. The helpers taking it are called
    // with no reference into it held.
    match message {
        // SAFETY: `state` as above.
        WM_TIMER if w.0 == PREVIEW_TIMER => unsafe { read_preview(hwnd, state) },
        WM_THEMECHANGED | WM_SYSCOLORCHANGE | WM_SETTINGCHANGE => {
            theme_controls(hwnd);
            // SAFETY: `state` as above; the list is the dialog's own.
            unsafe {
                if let Ok(list) = GetDlgItem(hwnd, FILES) {
                    let _ = refresh_images(list, state);
                }
            }
        }
        WM_ERASEBKGND => return theme::erase_dialog(hwnd, HDC(w.0 as *mut _)),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let background = if message == WM_CTLCOLOREDIT {
                COLOR_WINDOW
            } else {
                COLOR_BTNFACE
            };
            return theme::control_colors(HDC(w.0 as *mut _), background, false);
        }
        WM_COMMAND => match (w.0 & 0xffff) as i32 {
            // SAFETY: `state` as above.
            DESTINATION if w.0 >> 16 == EN_CHANGE as usize => set_text(hwnd, DIRECTORY_ERROR, ""),
            FILTER if w.0 >> 16 == EN_CHANGE as usize => unsafe { refresh_filter(hwnd, state) },
            SELECT_ALL | SELECT_NONE => {
                let select = (w.0 & 0xffff) as i32 == SELECT_ALL;
                // SAFETY: `state` as above; the selection changes with no
                // Win32 call inside.
                unsafe {
                    (*state).files.select_all(select);
                    refresh_priorities(hwnd, state);
                }
            }
            PRIORITY if w.0 >> 16 == CBN_SELCHANGE as usize => {
                // SAFETY: CB_GETCURSEL takes only integers, sent to the
                // dialog's own combo box; `state` as above, written only
                // after the selected rows were read from the list.
                unsafe {
                    if let (Ok(list), Ok(combo)) = (GetDlgItem(hwnd, FILES), GetDlgItem(hwnd, PRIORITY))
                    {
                        let choice = SendMessageW(combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        if let Some(&priority) = FilePriority::ALL.get(choice as usize) {
                            let rows: Vec<_> = selected_rows(list).collect();
                            (*state).files.set_priorities(&rows, priority);
                            refresh_priorities(hwnd, state);
                        }
                    }
                }
            }
            BROWSE => {
                let initial = read_text(hwnd, DESTINATION);
                if let dialog::DialogResult::Chosen(path) =
                    dialog::choose_folder(hwnd, "Save torrent to", &initial)
                {
                    set_text(hwnd, DESTINATION, &path.to_string_lossy());
                }
            }
            id if id == IDOK.0 => {
                // SAFETY: `state` as above; the clone is owned.
                let Some(prepared) = (unsafe { (*state).prepared.clone() }) else {
                    return LRESULT(0);
                };
                let directory = read_text(hwnd, DESTINATION).trim().to_string();
                // SAFETY: BM_GETCHECK and CB_GETCURSEL take only integers,
                // sent to the dialog's own controls.
                let (start, priority) = unsafe {
                    if let Ok(edit) = GetDlgItem(hwnd, DESTINATION) {
                        if directory.is_empty() {
                            set_text(hwnd, DIRECTORY_ERROR, "Enter a download folder.");
                            let _ = SetFocus(edit);
                            return LRESULT(0);
                        }
                    }
                    let start = GetDlgItem(hwnd, START).is_ok_and(|control| {
                        SendMessageW(control, BM_GETCHECK, WPARAM(0), LPARAM(0)).0
                            == BST_CHECKED.0 as isize
                    });
                    let priority = GetDlgItem(hwnd, TORRENT_PRIORITY)
                        .ok()
                        .and_then(|control| {
                            let index = SendMessageW(control, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            TorrentPriority::ALL.get(index as usize).copied()
                        })
                        .unwrap_or_default();
                    (start, priority)
                };
                // SAFETY: `state` as above; the store finishes before the
                // window is destroyed, and DestroyWindow acts on this dialog.
                unsafe {
                    (*state).accepted = Some(ReviewedTorrent {
                        prepared,
                        directory,
                        start,
                        priorities: (*state).files.priorities().to_vec(),
                        priority,
                    });
                    let _ = DestroyWindow(hwnd);
                }
            }
            id if id == IDCANCEL.0 => {
                // SAFETY: destroys this dialog's own window.
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            _ => {}
        },
        // SAFETY: for WM_NOTIFY from the list, `l` points to the notification
        // the list owns for the duration of this message, whose real type
        // `header.code` names: NMITEMACTIVATE for clicks, NMLVKEYDOWN for
        // LVN_KEYDOWN, NMLVDISPINFOW for LVN_GETDISPINFOW, whose item text
        // buffer holds `cchTextMax` units. `state` as above; `fill_item` only
        // borrows the files while it fills the item, without a Win32 call.
        WM_NOTIFY if w.0 == FILES as usize && l.0 != 0 => unsafe {
            let header = &*(l.0 as *const NMHDR);
            if header.code == NM_CLICK || header.code == NM_DBLCLK {
                let click = &*(l.0 as *const NMITEMACTIVATE);
                if let Some((row, flags)) = tree_hit(header.hwndFrom, click.ptAction) {
                    if header.code == NM_CLICK && flags == LVHT_ONITEMSTATEICON {
                        toggle_check(hwnd, state, row);
                    } else if click.uKeyFlags & (LVKF_CONTROL | LVKF_SHIFT) == 0
                        && ((header.code == NM_CLICK && flags == LVHT_ONITEMICON)
                            || (header.code == NM_DBLCLK && flags == LVHT_ONITEMLABEL))
                    {
                        toggle_branch(hwnd, state, row, None);
                    }
                }
                sync_priority_control(hwnd, state);
            } else if header.code == LVN_KEYDOWN {
                let key = (*(l.0 as *const NMLVKEYDOWN)).wVKey;
                if let Some(row) = next_row(header.hwndFrom, usize::MAX, LVNI_FOCUSED) {
                    match key {
                        key if key == VK_SPACE.0 => toggle_check(hwnd, state, row),
                        key if key == VK_LEFT.0 => toggle_branch(hwnd, state, row, Some(false)),
                        key if key == VK_RIGHT.0 => toggle_branch(hwnd, state, row, Some(true)),
                        _ => {}
                    }
                }
            } else if header.code == LVN_ITEMCHANGED || header.code == LVN_ODSTATECHANGED {
                if !(*state).updating_rows {
                    sync_priority_control(hwnd, state);
                }
            } else if header.code == LVN_GETDISPINFOW {
                let item = &mut (*(l.0 as *mut NMLVDISPINFOW)).item;
                fill_item(item, &(*state).files);
            }
        },
        WM_CLOSE => {
            // SAFETY: destroys this dialog's own window.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        // SAFETY: passes this message's own parameters on unchanged.
        _ => return unsafe { DefWindowProcW(hwnd, message, w, l) },
    }
    LRESULT(0)
}

/// Answer the list view's request for one cell of an owner-data row.
///
/// # Safety
///
/// If `item.mask` has LVIF_TEXT and `item.pszText` is not null, it points to
/// `item.cchTextMax` writable UTF-16 units.
unsafe fn fill_item(item: &mut LVITEMW, files: &FileSelection) {
    let row = files.entry(item.iItem as usize);
    if item.mask.contains(LVIF_STATE) && item.stateMask.0 & LVIS_STATEIMAGEMASK.0 != 0 {
        let image = row.as_ref().map_or(0, |row| row.check as u32);
        item.state.0 = (item.state.0 & !LVIS_STATEIMAGEMASK.0) | (image << 12);
    }
    if item.mask.contains(LVIF_IMAGE) {
        item.iImage = row.as_ref().map_or(0, |row| {
            if item.iSubItem != 0 || row.entry.file.is_some() {
                0
            } else if row.entry.collapsed {
                1
            } else {
                2
            }
        });
    }
    if item.mask.contains(LVIF_INDENT) {
        item.iIndent = row.as_ref().map_or(0, |row| row.entry.depth as i32);
    }
    if item.mask.contains(LVIF_TEXT) && !item.pszText.is_null() && item.cchTextMax > 0 {
        let size;
        let text = match row {
            Some(row) if item.iSubItem == 0 => row.entry.name,
            Some(row) if item.iSubItem == 1 => {
                size = TorrentRow::human_bytes(row.size);
                &size
            }
            Some(row) => row.priority.map_or("Mixed", FilePriority::as_str),
            None => "",
        };
        // SAFETY: the caller guarantees `pszText` points to `cchTextMax`
        // writable units, and `cchTextMax` was checked to be positive.
        let buffer = unsafe { std::slice::from_raw_parts_mut(item.pszText.0, item.cchTextMax as usize) };
        let mut length = 0;
        for unit in text.encode_utf16().take(buffer.len() - 1) {
            buffer[length] = unit;
            length += 1;
        }
        buffer[length] = 0;
    }
}
