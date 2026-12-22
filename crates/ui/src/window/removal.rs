//! Removal is opt-in. The preview and command both use the same frozen IDs.
use super::*;
use crate::{dialog, settings_dialog, theme};
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, HDC};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;

const CLASS: &str = "UnderpassRemoval";
const ACTION: i32 = 401;
const SHOW: i32 = 402;
const PATHS: i32 = 403;
const LIMIT: usize = 10;

struct Page {
    accepted: bool,
    torrents: Vec<(String, String, std::sync::Arc<[String]>)>,
}

impl Page {
    fn preview(&self, limit: usize) -> String {
        let mut lines = Vec::new();
        for (name, dir, files) in &self.torrents {
            if lines.len() >= limit {
                break;
            }
            let dir = dir.trim_end_matches(['/', '\\']);
            if files.is_empty() {
                lines.push(format!("{name}  ({dir})"));
            } else {
                for file in files.iter().take(limit - lines.len()) {
                    lines.push(format!("{name}  ·  {dir}\\{}", file.replace('/', "\\")));
                }
            }
        }
        lines.join("\r\n")
    }
}

pub(super) fn confirm(owner: HWND, st: St, ids: &[i64], delete: bool) -> bool {
    // SAFETY: copy the names and retain snapshot file arrays before entering
    // the modal loop. No reference into AppState survives the borrow.
    let torrents: Vec<_> = unsafe {
        ids.iter()
            .filter_map(|&id| (*st.0).model.row(id))
            .map(|r| (r.name.clone(), r.download_dir.clone(), r.files.clone()))
            .collect()
    };
    if torrents.is_empty() || torrents.len() != ids.len() {
        return false;
    }
    let subject = if torrents.len() == 1 {
        "1 torrent".into()
    } else {
        format!("{} torrents", torrents.len())
    };
    let (title, action, warning) = if delete {
        (
            format!("Delete downloaded files for {subject}?"),
            "Delete files",
            "This also removes the torrents from the list. File deletion cannot be undone.",
        )
    } else {
        (
            format!("Remove {subject} and keep downloaded files?"),
            "Remove from list",
            "Downloaded files stay in place. Torrent progress and settings will be removed.",
        )
    };
    let count: usize = torrents
        .iter()
        .map(|(_, _, files)| files.len().max(1))
        .sum();
    let page = Page {
        accepted: false,
        torrents,
    };
    let preview = page.preview(LIMIT);
    let dpi = dpi_of(owner);
    let px = |v| scale(v, dpi);
    let (font, heading) = settings_dialog::message_fonts(dpi);
    let modal = dialog::Modal {
        class: CLASS,
        title: &title,
        style: WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
        ex_style: WS_EX_DLGMODALFRAME,
        background: COLOR_BTNFACE,
        proc,
        bounds: (0, 0, 0, 0),
        pretranslate: Some(|hwnd, msg| {
            if msg.message != WM_KEYDOWN {
                return false;
            }
            // SAFETY: read only the focused control's ID. Enter is safe
            // unless an explicit action has received keyboard focus.
            unsafe {
                let id = match msg.wParam.0 {
                    0x1b => IDCANCEL.0,
                    0x0d => match GetDlgCtrlID(GetFocus()) {
                        id @ (ACTION | SHOW) => id,
                        _ => IDCANCEL.0,
                    },
                    _ => return false,
                };
                SendMessageW(hwnd, WM_COMMAND, WPARAM(id as usize), LPARAM(0));
            }
            true
        }),
    };
    let (page, result) = modal.run(owner, page, |hwnd| {
        settings_dialog::place_sized(hwnd, owner, dpi, 620, px(346));
        // SAFETY: labels are copied during creation, the font lives until
        // the modal loop exits and all children belong to the dialog.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let child = |id: i32,
                         class: PCWSTR,
                         label: &str,
                         style: WINDOW_STYLE,
                         x,
                         y,
                         width,
                         height|
             -> windows::core::Result<HWND> {
                let text = to_wide(label);
                let c = CreateWindowExW(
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
                )?;
                if let Some(f) = if id == 404 { heading } else { font } {
                    SendMessageW(c, WM_SETFONT, WPARAM(f.0 as usize), LPARAM(0));
                }
                if matches!(id, SHOW | ACTION) || id == IDCANCEL.0 {
                    crate::dialog_button::install(c, None)?;
                }
                Ok(c)
            };
            child(404, w!("STATIC"), &title, WINDOW_STYLE(0), 16, 14, 588, 24)?;
            child(405, w!("STATIC"), warning, WINDOW_STYLE(0), 16, 42, 588, 38)?;
            child(
                PATHS,
                w!("EDIT"),
                &preview,
                WS_TABSTOP
                    | WS_BORDER
                    | WS_VSCROLL
                    | WS_HSCROLL
                    | WINDOW_STYLE(
                        (ES_MULTILINE | ES_READONLY | ES_AUTOHSCROLL | ES_AUTOVSCROLL) as u32,
                    ),
                16,
                80,
                588,
                202,
            )?;
            if count > LIMIT {
                child(
                    SHOW,
                    w!("BUTTON"),
                    &format!("Show all ({count})"),
                    WS_TABSTOP,
                    16,
                    298,
                    170,
                    30,
                )?;
            }
            child(ACTION, w!("BUTTON"), action, WS_TABSTOP, 342, 298, 150, 30)?;
            let cancel = child(
                IDCANCEL.0,
                w!("BUTTON"),
                "Cancel",
                WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                502,
                298,
                102,
                30,
            )?;
            theme::theme_dialog(hwnd);
            Ok(Some(cancel))
        }
    });
    for f in [font, heading].into_iter().flatten() {
        // SAFETY: the dialog and all controls using the fonts are gone.
        let _ = unsafe { DeleteObject(HGDIOBJ(f.0)) };
    }
    result.is_ok() && page.accepted
}

// SAFETY: called only by Windows with genuine window message parameters.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: WM_CREATE carries the creation structure. Only Modal::run
    // creates CLASS windows, with a RefCell<Page> live until destruction.
    unsafe {
        match msg {
            WM_CREATE => {
                dialog::adopt_page(hwnd, l);
            }
            WM_COMMAND => {
                let Some(cell) = dialog::page_cell(hwnd, CLASS) else {
                    return LRESULT(0);
                };
                let cell = cell.cast::<std::cell::RefCell<Page>>().as_ref();
                match (w.0 & 0xffff) as i32 {
                    SHOW => {
                        if let (Some(text), Ok(field)) = (
                            dialog::borrow_page(cell, |p| to_wide(&p.preview(usize::MAX))),
                            GetDlgItem(hwnd, PATHS),
                        ) {
                            let _ = SetWindowTextW(field, PCWSTR(text.as_ptr()));
                            let _ = SetFocus(field);
                            if let Ok(button) = GetDlgItem(hwnd, SHOW) {
                                let _ = ShowWindow(button, SW_HIDE);
                            }
                        }
                    }
                    ACTION => {
                        dialog::borrow_page(cell, |p| p.accepted = true);
                        let _ = DestroyWindow(hwnd);
                    }
                    id if id == IDCANCEL.0 => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            WM_ERASEBKGND => return theme::erase_dialog(hwnd, HDC(w.0 as *mut _)),
            WM_CTLCOLORSTATIC => {
                return theme::control_colors(
                    HDC(w.0 as *mut _),
                    if GetDlgCtrlID(HWND(l.0 as *mut _)) == PATHS {
                        COLOR_WINDOW
                    } else {
                        COLOR_BTNFACE
                    },
                    false,
                )
            }
            _ => return DefWindowProcW(hwnd, msg, w, l),
        }
        LRESULT(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive only our own modal window, from its disabled test owner.
    unsafe extern "system" fn owner_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: the messages carry scalar test inputs only. Check the
        // popup's class and ownership before exercising its controls.
        unsafe {
            if msg != WM_APP {
                return DefWindowProcW(hwnd, msg, w, l);
            }
            let dialog = GetLastActivePopup(hwnd);
            if dialog == hwnd || dialog::page_cell(dialog, CLASS).is_none() {
                PostQuitMessage(1);
                return LRESULT(0);
            }
            let focus = GetFocus();
            if GetDlgCtrlID(focus) != IDCANCEL.0 {
                let _ = DestroyWindow(dialog);
                return LRESULT(0);
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
            match w.0 {
                13 | 27 => {
                    let _ = PostMessageW(focus, WM_KEYDOWN, w, LPARAM(0));
                }
                0 => {
                    let _ = PostMessageW(dialog, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                _ => {
                    if let Ok(show) = GetDlgItem(dialog, SHOW) {
                        SendMessageW(show, BM_CLICK, WPARAM(0), LPARAM(0));
                    }
                    if let Ok(button) = GetDlgItem(dialog, ACTION) {
                        SendMessageW(button, BM_CLICK, WPARAM(0), LPARAM(0));
                    } else {
                        let _ = DestroyWindow(dialog);
                    }
                }
            }
            LRESULT(0)
        }
    }

    #[test]
    fn only_explicit_confirmation_dispatches_removal() {
        use super::super::tests::{sample, state_with};
        use crate::model::{Command, UiState};
        let mut s = state_with(
            (1..=11)
                .map(|id| sample(id, "test", UiState::Paused))
                .collect(),
        );
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        s.tx = tx.into();
        let st = St(&raw mut s);
        // SAFETY: private test class and owner, destroyed before the
        // test ends. No engine runs, commands go only to the receiver.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let class = w!("UnderpassRemovalTestOwner");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(owner_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            });
            let owner = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                None,
                WS_POPUP,
                0,
                0,
                800,
                600,
                None,
                None,
                instance,
                None,
            )
            .unwrap();
            for (command, delete) in [
                (BTN_REMOVE, false),
                (IDM_EDIT_REMOVE_KEEP, false),
                (IDM_EDIT_REMOVE_DELETE, true),
            ] {
                for (input, n) in [(13, 1), (27, 11), (0, 1), (1, 1), (1, 11)] {
                    s.selected = (1..=n).collect();
                    SetWindowLongPtrW(owner, GWLP_USERDATA, 0);
                    PostMessageW(owner, WM_APP, WPARAM(input), LPARAM(0)).unwrap();
                    commands::handle_command(owner, st, command);
                    assert_eq!(
                        GetWindowLongPtrW(owner, GWLP_USERDATA),
                        1,
                        "initial focus must be Cancel"
                    );
                    if input == 1 {
                        for expected in 1..=n {
                            assert!(
                                matches!(rx.try_recv(),Ok(Command::Remove{id,delete_data}) if id==expected && delete_data==delete)
                            );
                        }
                    }
                    assert!(rx.try_recv().is_err());
                }
            }
            DestroyWindow(owner).unwrap();
        }
    }

    #[test]
    fn preview_expands_across_directories_and_includes_every_file() {
        let page = Page {
            accepted: false,
            torrents: (0..11)
                .map(|i| {
                    (
                        format!("Torrent {i}"),
                        if i < 10 {
                            r"C:\first\".into()
                        } else {
                            r"D:\second".into()
                        },
                        vec![format!("dir/file{i}.bin")].into(),
                    )
                })
                .collect(),
        };
        let preview = page.preview(LIMIT);
        assert_eq!(preview.lines().count(), 10);
        assert!(preview.contains(r"C:\first\dir\file0.bin"));
        assert!(!preview.contains("second"));
        let all = page.preview(usize::MAX);
        assert_eq!(all.lines().count(), 11);
        assert!(all.ends_with(r"D:\second\dir\file10.bin"));
    }
}
