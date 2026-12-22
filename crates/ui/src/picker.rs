use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::{dialog::DialogResult, dialog_button, icons, theme};

const PATH: i32 = 101;
const LIST: i32 = 102;
const UP: i32 = 103;
const ALL_FILES: i32 = 104;
const STATUS: i32 = 105;

struct Picker<'a> {
    dir: Option<PathBuf>,
    entries: Vec<PathBuf>,
    filter: Option<(&'a str, &'a str)>,
    selected: Option<PathBuf>,
    font: Option<HFONT>,
    /// The folder being listed is read on a worker thread, so a slow or
    /// unreachable drive never stalls the window. Each listing has a number;
    /// only the newest one's result is shown.
    listing: u64,
    listed: std::sync::Arc<std::sync::Mutex<Option<(u64, Listing)>>>,
}

/// A folder's entries, directories first, as (is a directory, name, path); or
/// why it could not be read.
type Listing = Result<Vec<(bool, std::ffi::OsString, PathBuf)>, String>;

const CLASS: &str = "UnderpassPathPicker";

/// Run `f` on the picker of window `hwnd`; `None` for another window, or
/// while the picker is in use further up the stack.
fn with_picker<R>(hwnd: HWND, f: impl for<'p> FnOnce(&mut Picker<'p>) -> R) -> Option<R> {
    let cell = crate::dialog::page_cell(hwnd, CLASS)?;
    // SAFETY: `page_cell` checked the window is a picker, and only `choose`
    // creates those, through `Modal::run` with a `RefCell<Picker>` that
    // outlives the window. `f` works for any lifetime, so the `'static`
    // named here is never relied on.
    let cell = unsafe { cell.cast::<std::cell::RefCell<Picker<'static>>>().as_ref() };
    crate::dialog::borrow_page(cell, f)
}

/// The message a listing thread posts when its result is in the slot.
fn listed_message() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: registering a message name is a lookup with no preconditions.
    *ID.get_or_init(|| unsafe { RegisterWindowMessageW(w!("UnderpassPickerListed")) })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn path_text(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

pub(crate) fn choose(
    owner: HWND,
    title: &str,
    initial: &str,
    filter: Option<(&str, &str)>,
) -> DialogResult {
    let path = Path::new(initial);
    let dir = [Some(path), path.parent()]
        .into_iter()
        .flatten()
        .find(|p| p.is_absolute() && p.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| {
            let downloads = PathBuf::from(crate::dialog::default_download_dir());
            downloads.is_dir().then_some(downloads)
        });
    let picker = Picker {
        dir,
        entries: Vec::new(),
        filter,
        selected: None,
        font: None,
        listing: 0,
        listed: Default::default(),
    };
    // SAFETY: queries of the owner window, which fail harmlessly if it is
    // gone.
    let (dpi, parent) = unsafe {
        let mut parent = RECT::default();
        let _ = GetWindowRect(owner, &mut parent);
        (GetDpiForWindow(owner).max(96) as i32, parent)
    };
    let scale = |v| v * dpi / 96;
    let (width, height) = (scale(580), scale(432));
    let modal = crate::dialog::Modal {
        class: CLASS,
        title,
        style: WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
        ex_style: WS_EX_DLGMODALFRAME,
        background: COLOR_BTNFACE,
        proc,
        bounds: (
            parent.left + (parent.right - parent.left - width) / 2,
            parent.top + (parent.bottom - parent.top - height) / 2,
            width,
            height,
        ),
        pretranslate: Some(enter_key),
    };
    let initial_file = path.is_file().then_some(path);
    let (mut picker, built) = modal.run(owner, picker, |hwnd| build(hwnd, dpi, initial_file));
    if let Some(font) = picker.font.take() {
        // SAFETY: the font was made for the picker, whose window is gone.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    match built {
        Ok(()) => picker
            .selected
            .map_or(DialogResult::Cancelled, DialogResult::Chosen),
        Err(err) => DialogResult::Failed(format!("could not open the picker: {err}")),
    }
}

/// Enter opens the selected entry when the list has the focus, and presses
/// the default button anywhere else.
fn enter_key(hwnd: HWND, message: &MSG) -> bool {
    if message.message != WM_KEYDOWN || message.wParam.0 != 13 {
        return false;
    }
    // SAFETY: a focus query and a message to the picker's own window, whose
    // WM_COMMAND handler takes no pointer from it.
    unsafe {
        let action = if GetFocus() == GetDlgItem(hwnd, LIST).unwrap_or_default() {
            (2 << 16) | LIST as usize
        } else {
            IDOK.0 as usize
        };
        SendMessageW(hwnd, WM_COMMAND, WPARAM(action), LPARAM(0));
    }
    true
}

/// Create the picker's controls and list its first folder.
fn build(hwnd: HWND, dpi: i32, initial_file: Option<&Path>) -> windows::core::Result<Option<HWND>> {
    let scale = |v| v * dpi / 96;
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: `metrics` is a whole NONCLIENTMETRICSW with its cbSize set,
    // which is what SPI_GETNONCLIENTMETRICS writes into, and the pointer is
    // only used during the call.
    let (module, font) = unsafe {
        let module = GetModuleHandleW(None)?;
        let font = if windows::Win32::UI::HiDpi::SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&raw mut metrics).cast()),
            0,
            dpi as u32,
        )
        .is_ok()
        {
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            (!font.is_invalid()).then_some(font)
        } else {
            None
        };
        (module, font)
    };
    let filter = with_picker(hwnd, |picker| {
        picker.font = font;
        picker.filter.map(|(description, pattern)| (description.to_string(), pattern.to_string()))
    })
    .flatten();
    let folder_picker = filter.is_none();
    let controls = [
        (
            PATH,
            w!("EDIT"),
            w!(""),
            WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            12,
            12,
            470,
            28,
            None,
        ),
        (
            UP,
            w!("BUTTON"),
            w!("Up"),
            WS_TABSTOP,
            492,
            12,
            62,
            28,
            Some(&icons::CHEVRON_UP),
        ),
        (
            LIST,
            w!("LISTBOX"),
            w!(""),
            WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE(
                    (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS)
                        as u32,
                ),
            12,
            45,
            542,
            272,
            None,
        ),
        (
            STATUS,
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(0),
            12,
            324,
            542,
            20,
            None,
        ),
        (
            IDOK.0,
            w!("BUTTON"),
            if folder_picker {
                w!("Select folder")
            } else {
                w!("Open file")
            },
            WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            330,
            352,
            124,
            30,
            Some(if folder_picker {
                &icons::FOLDER_OPEN
            } else {
                &icons::FILE
            }),
        ),
        (
            IDCANCEL.0,
            w!("BUTTON"),
            w!("Cancel"),
            WS_TABSTOP,
            464,
            352,
            90,
            30,
            Some(&icons::X),
        ),
    ];
    for (id, class, text, style, x, y, w, h, icon) in controls {
        // SAFETY: the class and caption are static `w!` strings, the parent
        // is the picker's own window, and the messages sent to the new
        // control carry plain values (a font handle, an item height).
        unsafe {
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                WS_CHILD | WS_VISIBLE | style,
                scale(x),
                scale(y),
                scale(w),
                scale(h),
                hwnd,
                HMENU(id as *mut _),
                module,
                None,
            )?;
            if let Some(font) = font {
                SendMessageW(child, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
            }
            if let Some(icon) = icon {
                dialog_button::install(child, Some(icon))?;
            }
            if id == LIST {
                SendMessageW(
                    child,
                    LB_SETITEMHEIGHT,
                    WPARAM(0),
                    LPARAM(scale(23) as isize),
                );
            }
        }
    }
    if let Some((description, pattern)) = filter {
        let label = wide(&format!("Show all files ({description}: {pattern})"));
        // SAFETY: `label` is NUL-terminated and outlives the call that copies
        // it; the parent is the picker's own window and WM_SETFONT carries a
        // handle, not a pointer.
        unsafe {
            let checkbox = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                PCWSTR(label.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                scale(12),
                scale(352),
                scale(306),
                scale(30),
                hwnd,
                HMENU(ALL_FILES as *mut _),
                module,
                None,
            )?;
            if let Some(font) = font {
                SendMessageW(checkbox, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
            }
            dialog_button::install(checkbox, None)?;
        }
    }
    with_picker(hwnd, |picker| refresh_entries(hwnd, picker));
    if let Some(file) = initial_file {
        set_text(hwnd, PATH, &path_text(file));
    }
    theme::theme_dialog(hwnd);
    // SAFETY: a lookup of the picker's own control; a stale handle makes it
    // fail.
    Ok(unsafe { GetDlgItem(hwnd, PATH) }.ok())
}

/// Set control `id`'s text to `value`, which must hold a NUL; one without is
/// ignored rather than read past its end.
fn set_text(hwnd: HWND, id: i32, value: &[u16]) {
    if !value.contains(&0) {
        return;
    }
    // SAFETY: `value` holds a NUL (checked above), so the control reads only
    // within it; a stale handle makes the calls fail.
    unsafe {
        if let Ok(control) = GetDlgItem(hwnd, id) {
            let _ = SetWindowTextW(control, PCWSTR(value.as_ptr()));
        }
    }
}

/// Show the current folder: the drives at the top, read here, or a folder,
/// read on a worker thread that posts `listed_message` when it is done.
fn refresh_entries(hwnd: HWND, picker: &mut Picker<'_>) {
    // SAFETY: a query of the picker's own checkbox; BM_GETCHECK takes no
    // pointer, and a missing control is handled.
    let show_all = unsafe {
        GetDlgItem(hwnd, ALL_FILES)
            .is_ok_and(|check| SendMessageW(check, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == 1)
    };
    picker.listing += 1;
    let Some(dir) = picker.dir.clone() else {
        set_text(hwnd, PATH, &[0]);
        set_text(hwnd, STATUS, &[0]);
        // SAFETY: returns a bit mask and takes nothing.
        let drives = unsafe { GetLogicalDrives() };
        let entries = (0..26u8)
            .filter(|index| drives & (1 << index) != 0)
            .map(|index| {
                let root = format!("{}:\\", (b'A' + index) as char);
                (true, root.clone().into(), PathBuf::from(root))
            })
            .collect();
        fill_list(hwnd, picker, entries);
        return;
    };
    set_text(hwnd, PATH, &path_text(&dir));
    set_text(hwnd, STATUS, &wide("Listing this folder..."));
    fill_list(hwnd, picker, Vec::new());
    let pattern = picker
        .filter
        .map(|(_, pattern)| pattern.to_string())
        .filter(|pattern| !show_all && pattern != "*.*");
    let files = picker.filter.is_some();
    let (listing, slot, target) = (picker.listing, picker.listed.clone(), hwnd.0 as isize);
    std::thread::spawn(move || {
        let listed = list_folder(&dir, files, pattern.as_deref());
        if let Ok(mut slot) = slot.lock() {
            *slot = Some((listing, listed));
        }
        // SAFETY: posting to a window that is gone fails harmlessly; the
        // message carries no pointer.
        let _ = unsafe { PostMessageW(HWND(target as *mut _), listed_message(), WPARAM(0), LPARAM(0)) };
    });
}

/// A folder's subfolders, and with `files` its files that match `pattern`
/// (all of them when `None`), directories first and then by name.
fn list_folder(dir: &Path, files: bool, pattern: Option<&str>) -> Listing {
    let items = std::fs::read_dir(dir).map_err(|e| format!("Could not list this folder ({e})"))?;
    let mut entries = Vec::new();
    for item in items.flatten() {
        let path = item.path();
        let directory = path.is_dir();
        let matches = files
            && pattern.is_none_or(|pattern| {
                // Several patterns are separated by `;`, as in "*.dat;*.p2p".
                path.extension().is_some_and(|ext| {
                    pattern
                        .split(';')
                        .filter_map(|p| p.trim().strip_prefix("*."))
                        .any(|suffix| ext.eq_ignore_ascii_case(suffix))
                })
            });
        if directory || matches {
            entries.push((directory, item.file_name(), path));
        }
    }
    entries.sort_by_cached_key(|(directory, name, _)| (!directory, name.to_string_lossy().to_lowercase()));
    Ok(entries)
}

/// Take a finished listing, if it is the newest, and show it.
fn show_listing(hwnd: HWND, picker: &mut Picker<'_>) {
    let taken = picker.listed.lock().ok().and_then(|mut slot| slot.take());
    let Some((listing, listed)) = taken else {
        return;
    };
    if listing != picker.listing {
        return;
    }
    match listed {
        Ok(entries) => {
            set_text(hwnd, STATUS, &[0]);
            fill_list(hwnd, picker, entries);
        }
        Err(reason) => set_text(hwnd, STATUS, &wide(&reason)),
    }
}

/// Put `entries` in the list box, and their paths in the same order in
/// `picker.entries`.
fn fill_list(hwnd: HWND, picker: &mut Picker<'_>, entries: Vec<(bool, std::ffi::OsString, PathBuf)>) {
    // SAFETY: messages to the picker's own list box that carry no pointer; a
    // stale handle makes them fail.
    let list = unsafe {
        let list = GetDlgItem(hwnd, LIST).unwrap_or_default();
        SendMessageW(list, WM_SETREDRAW, WPARAM(0), LPARAM(0));
        SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        list
    };
    picker.entries.clear();
    for (directory, name, path) in entries {
        let mut label: Vec<u16> = name.encode_wide().collect();
        if directory && !label.ends_with(&[b'\\' as u16]) {
            label.push(b'\\' as u16);
        }
        label.push(0);
        // SAFETY: `label` is NUL-terminated and alive for the call, and the
        // list box has LBS_HASSTRINGS, so LB_ADDSTRING copies it rather than
        // keeping the pointer; LB_SETITEMDATA stores a plain number.
        let added = unsafe {
            let index = SendMessageW(
                list,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(label.as_ptr() as isize),
            )
            .0;
            if index >= 0 {
                SendMessageW(
                    list,
                    LB_SETITEMDATA,
                    WPARAM(index as usize),
                    LPARAM(isize::from(directory)),
                );
            }
            index >= 0
        };
        if added {
            picker.entries.push(path);
        }
    }
    // SAFETY: plain-valued calls on the picker's own list box.
    unsafe {
        SendMessageW(list, WM_SETREDRAW, WPARAM(1), LPARAM(0));
        let _ = InvalidateRect(list, None, true);
    }
}

/// The list box owns the names and keyboard selection. Its item data records
/// whether each entry is a file or directory so painting needs no disk access.
fn draw_entry(item: &DRAWITEMSTRUCT) {
    let dc = item.hDC;
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    let background = if selected {
        COLOR_HIGHLIGHT
    } else {
        COLOR_WINDOW
    };
    // SAFETY: fills the item's rectangle on the DC the system lent for this
    // WM_DRAWITEM; a brush from theme_brush is a shared one, not ours to free.
    unsafe {
        FillRect(dc, &item.rcItem, theme::theme_brush(dc, background));
    }

    let list = item.hwndItem;
    let index = WPARAM(item.itemID as usize);
    if item.itemID != u32::MAX {
        // SAFETY: LB_GETTEXTLEN takes no pointer.
        let len = unsafe { SendMessageW(list, LB_GETTEXTLEN, index, LPARAM(0)).0 };
        if len >= 0 {
            let mut label = vec![0u16; len as usize + 1];
            // SAFETY: the buffer holds `len + 1` units, as LB_GETTEXT needs
            // for `len` characters and the NUL.
            let copied = unsafe {
                SendMessageW(list, LB_GETTEXT, index, LPARAM(label.as_mut_ptr() as isize)).0
            };
            if copied >= 0 {
                // SAFETY: a DPI query of the list box; a stale handle gives 0.
                let dpi = unsafe { GetDpiForWindow(list) }.max(96) as i32;
                let size = 16 * dpi / 96;
                let mut rect = item.rcItem;
                let left = rect.left + 6 * dpi / 96;
                let top = rect.top + (rect.bottom - rect.top - size) / 2;
                let foreground = theme::win_color(if selected {
                    COLOR_HIGHLIGHTTEXT
                } else {
                    COLOR_WINDOWTEXT
                });
                let icon = if item.itemData == 1 {
                    icons::FOLDER_OPEN
                } else {
                    icons::FILE
                };
                icons::draw(dc, icon, left, top, size, foreground);

                // SAFETY: the DC's state is saved before the list's font and
                // text colours are selected into it and restored after, so
                // the system gets its DC back as it lent it; DrawTextW is
                // given the copied text as a slice.
                unsafe {
                    let saved = SaveDC(dc);
                    if saved != 0 {
                        let font = SendMessageW(list, WM_GETFONT, WPARAM(0), LPARAM(0));
                        if font.0 != 0 {
                            SelectObject(dc, HGDIOBJ(font.0 as *mut _));
                        }
                        SetBkMode(dc, TRANSPARENT);
                        SetTextColor(dc, foreground);
                        rect.left = left + size + 6 * dpi / 96;
                        rect.right -= 6 * dpi / 96;
                        DrawTextW(
                            dc,
                            &mut label[..copied as usize],
                            &mut rect,
                            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
                        );
                        let _ = RestoreDC(dc, saved);
                    }
                }
            }
        }
    }
    if item.itemState.0 & (ODS_FOCUS.0 | ODS_NOFOCUSRECT.0) == ODS_FOCUS.0 {
        // SAFETY: draws on the DC the system lent for this WM_DRAWITEM.
        let _ = unsafe { DrawFocusRect(dc, &item.rcItem) };
    }
}

fn typed_path(hwnd: HWND, picker: &Picker<'_>) -> Option<PathBuf> {
    // SAFETY: GetWindowTextW is handed the buffer as a slice, so it writes
    // only within it; a stale handle makes the calls fail.
    let (value, len) = unsafe {
        let edit = GetDlgItem(hwnd, PATH).ok()?;
        let mut value = vec![0; GetWindowTextLengthW(edit) as usize + 1];
        let len = GetWindowTextW(edit, &mut value) as usize;
        (value, len)
    };
    if len == 0 {
        return None;
    }
    let path = PathBuf::from(std::ffi::OsString::from_wide(&value[..len]));
    if path.is_absolute() {
        Some(path)
    } else {
        picker.dir.as_ref().map(|dir| dir.join(path))
    }
}

fn accept(hwnd: HWND, picker: &mut Picker<'_>, path: PathBuf, navigate: bool) {
    if path.is_dir() && (navigate || picker.filter.is_some()) {
        picker.dir = Some(path);
        refresh_entries(hwnd, picker);
    } else if (picker.filter.is_none() && path.is_dir())
        || (picker.filter.is_some() && path.is_file())
    {
        picker.selected = Some(path);
        // SAFETY: closes the picker's own window; the messages this sends
        // back to `proc` find the page borrowed and are skipped.
        let _ = unsafe { DestroyWindow(hwnd) };
    } else {
        set_text(hwnd, STATUS, &wide("Enter an existing path."));
    }
}

/// The picker's window procedure.
///
/// # Safety
///
/// Called by Windows for a window of the picker's class, with a message's
/// genuine parameters.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            // SAFETY: this is WM_NCCREATE, so `l` points to the window's
            // CREATESTRUCTW, as adopt_page requires.
            unsafe { crate::dialog::adopt_page(hwnd, l) };
        }
        msg if msg == listed_message() => {
            with_picker(hwnd, |picker| show_listing(hwnd, picker));
            return LRESULT(0);
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            theme::theme_dialog(hwnd);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return theme::erase_dialog(hwnd, HDC(w.0 as *mut _)),
        WM_DRAWITEM if w.0 == LIST as usize => {
            // SAFETY: `l` is WM_DRAWITEM's LPARAM: a DRAWITEMSTRUCT the
            // system owns for the duration of this message.
            draw_entry(unsafe { &*(l.0 as *const DRAWITEMSTRUCT) });
            return LRESULT(1);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let background = if msg == WM_CTLCOLORSTATIC {
                COLOR_BTNFACE
            } else {
                COLOR_WINDOW
            };
            return theme::control_colors(HDC(w.0 as *mut _), background, false);
        }
        WM_COMMAND if (w.0 & 0xffff) as i32 != PATH => {
            with_picker(hwnd, |picker| match (w.0 & 0xffff) as i32 {
                IDCANCEL_ID => {
                    // SAFETY: closes the picker's own window; the messages
                    // this sends back find the page borrowed and are skipped.
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                IDOK_ID => {
                    if let Some(path) = typed_path(hwnd, picker) {
                        accept(hwnd, picker, path, false);
                    } else {
                        set_text(hwnd, STATUS, &wide("Select an item or enter its path."));
                    }
                }
                UP => {
                    picker.dir = picker
                        .dir
                        .as_deref()
                        .and_then(Path::parent)
                        .map(Path::to_path_buf);
                    refresh_entries(hwnd, picker);
                }
                ALL_FILES => refresh_entries(hwnd, picker),
                LIST => {
                    // SAFETY: LB_GETCURSEL on the picker's own list box takes
                    // no pointer.
                    let index = unsafe {
                        let list = GetDlgItem(hwnd, LIST).unwrap_or_default();
                        SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 as usize
                    };
                    if let Some(path) = picker.entries.get(index).cloned() {
                        set_text(hwnd, PATH, &path_text(&path));
                        if w.0 >> 16 == LBN_DBLCLK as usize {
                            accept(hwnd, picker, path, true);
                        }
                    }
                }
                _ => {}
            });
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: hands the message on with the parameters Windows gave it.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

const IDOK_ID: i32 = IDOK.0;
const IDCANCEL_ID: i32 = IDCANCEL.0;
