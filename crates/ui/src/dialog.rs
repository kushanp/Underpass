//! Modal dialogs the window needs: a `.torrent` file chooser, a download
//! folder prompt, and a magnet-link prompt (FR-1, FR-2, FR-5, FR-39), plus
//! the file and folder pickers behind the settings dialog's Browse buttons.
//!
//! Path pickers and text prompts use Win32 controls.

use crate::input::expand_magnet;
use std::path::PathBuf;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetSysColorBrush, COLOR_WINDOW, SYS_COLOR_INDEX};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::EM_SETSEL;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_CTLCOLORSTATIC, WM_CTLCOLOREDIT, WM_ERASEBKGND, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem,
    GetMessageW,
    IsDialogMessageW, IsWindow, LoadCursorW, PostQuitMessage, RegisterClassW, SendMessageW,
    SetWindowTextW, ShowWindow,
    TranslateMessage, HMENU, IDCANCEL,
    IDOK, MSG, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CREATE,
    WM_GETTEXT, WS_CAPTION, WS_POPUP, WS_SYSMENU, CREATESTRUCTW, GWLP_USERDATA, GetClassNameW,
    GetWindowLongPtrW, IDC_ARROW, SetWindowLongPtrW, WNDCLASSW,
};

/// Child-control styles for the prompt, as one DWORD each:
/// WS_CHILD | WS_VISIBLE, plus the per-class bits.
const CHILD_LABEL: u32 = 0x4000_0000 | 0x1000_0000 | 0x0000_0002; // SS_LEFT
const CHILD_EDIT: u32 =
    0x4000_0000 | 0x1000_0000 | 0x0080_0000 | 0x0080; // WS_BORDER | ES_AUTOHSCROLL
const CHILD_BUTTON: u32 = 0x4000_0000 | 0x1000_0000 | 0x0000_0001; // BS_DEFPUSHBUTTON

/// The prompt window's size in pixels, enough for the label, edit, and buttons.
const PROMPT_WIDTH: i32 = 360;
const PROMPT_HEIGHT: i32 = 150;

/// The widest path the chooser will return, in UTF-16 code units.
const MAX_PATH_UNITS: usize = 1024;

/// What a dialog produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogResult {
    /// The user chose a file path.
    Chosen(PathBuf),
    /// The user typed some text (a magnet link, a folder).
    Typed(String),
    /// The user cancelled.
    Cancelled,
    /// The dialog failed; the message is for the log (FR-50).
    Failed(String),
}

impl DialogResult {
    /// The chosen file path, if a file was picked.
    pub fn path(&self) -> Option<&std::path::Path> {
        match self {
            DialogResult::Chosen(p) => Some(p),
            _ => None,
        }
    }

    /// The typed text, if the dialog was a text prompt.
    pub fn text(&self) -> Option<&str> {
        match self {
            DialogResult::Typed(t) => Some(t),
            _ => None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, DialogResult::Cancelled)
    }
}

/// Show the "open a `.torrent`" dialog, blocked on the UI thread.
///
/// The dialog is modal and runs a nested message loop, which is correct here:
/// the window is the only thing the user can act on while it is open, and the
/// engine thread keeps running behind it (FR-51).
pub fn choose_torrent_file(owner: HWND) -> DialogResult {
    choose_file(owner, "Add torrent", "Torrent files", "*.torrent", "")
}

/// Show an "open file" dialog listing `description` files that match
/// `pattern`, such as `"*.conf"`. It starts at `initial` when that names an
/// existing file, or in its folder when only the folder exists.
pub fn choose_file(
    owner: HWND,
    title: &str,
    description: &str,
    pattern: &str,
    initial: &str,
) -> DialogResult {
    crate::picker::choose(owner, title, initial, Some((description, pattern)))
}

/// Show the folder picker, starting in `initial` when it exists.
pub fn choose_folder(owner: HWND, title: &str, initial: &str) -> DialogResult {
    crate::picker::choose(owner, title, initial, None)
}

/// Show the "set download folder" prompt, pre-filled with `initial`, the
/// torrent's current folder (FR-9).
pub fn prompt_for_folder(owner: HWND, initial: &str) -> DialogResult {
    prompt_dir(owner, "Set download folder", "Folder:", initial)
}

/// Ask where a torrent's data should be saved, while adding it (FR-5).
///
/// `initial` is what the add flow knows already: the folder the `.torrent`
/// file came from, or the user's Downloads folder for a magnet link.
pub fn prompt_for_download_dir(owner: HWND, initial: &str) -> DialogResult {
    prompt_dir(owner, "Save torrent data", "Folder:", initial)
}

/// The shared folder prompt: a text field, because a folder picker would open
/// a second modal dialog on top of the one the add flow already ran.
fn prompt_dir(owner: HWND, title: &str, label: &str, initial: &str) -> DialogResult {
    match prompt_text(owner, title, label, initial) {
        DialogResult::Typed(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                DialogResult::Cancelled
            } else {
                DialogResult::Chosen(PathBuf::from(trimmed))
            }
        }
        other => other,
    }
}

/// Show the "paste a magnet link" prompt (FR-2), pre-filled with `initial`:
/// a magnet already on the clipboard, or the start of one as a hint.
pub fn prompt_for_magnet(owner: HWND, initial: Option<&str>) -> DialogResult {
    // A magnet can be pasted whole or typed as a bare 40-hex info hash, so the
    // hint shows the full form.
    match prompt_text(
        owner,
        "Add torrent link",
        "Torrent URL, magnet link, or info hash:",
        initial.unwrap_or_default(),
    ) {
        DialogResult::Typed(text) => {
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                DialogResult::Cancelled
            } else {
                // A bare hash is accepted and expanded, because that is what
                // people copy out of a browser address bar.
                DialogResult::Typed(expand_magnet(&trimmed))
            }
        }
        other => other,
    }
}

/// The default download folder suggested to the user (FR-5, FR-8). It lives
/// in `underpass-disk`, so the headless host has it without the window.
pub use underpass_disk::default_download_dir;

/// Show a single-line text prompt and return what the user typed.
///
/// A hand-built `DLGTEMPLATE` is not used: the layout has to be exactly
/// right for the dialog manager's parser, and a malformed one fails silently or
/// faults. Instead the prompt is an ordinary overlapped window with the same
/// child controls the main window uses, so it is created through the same
/// well-trodden path.
fn prompt_text(owner: HWND, title: &str, label: &str, initial: &str) -> DialogResult {
    let modal = Modal {
        class: PROMPT_CLASS,
        title,
        style: WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0),
        ex_style: WINDOW_EX_STYLE(0),
        background: COLOR_WINDOW,
        proc: prompt_proc,
        bounds: (0, 0, PROMPT_WIDTH, PROMPT_HEIGHT),
        pretranslate: None,
    };
    let prompt = Prompt {
        label: wide(label),
        initial: initial.to_string(),
        typed: None,
    };
    let (prompt, created) = modal.run(owner, prompt, |_| Ok(None));
    if let Err(e) = created {
        underpass_log::error!("the prompt window could not be created: {e}");
        return DialogResult::Failed("the prompt window failed".into());
    }
    match prompt.typed.map(|text| text.trim().to_string()) {
        None => DialogResult::Cancelled,
        Some(text) if text.is_empty() => DialogResult::Failed("the prompt produced no text".into()),
        Some(text) => DialogResult::Typed(text),
    }
}

/// The prompt's page: what it asks, what it starts with, and, once OK is
/// pressed, what was typed.
struct Prompt {
    label: Vec<u16>,
    initial: String,
    typed: Option<String>,
}

const PROMPT_CLASS: &str = "UnderpassPrompt";

/// Run `f` on the prompt page of window `hwnd`.
fn with_prompt<R>(hwnd: HWND, f: impl FnOnce(&mut Prompt) -> R) -> Option<R> {
    let cell = page_cell(hwnd, PROMPT_CLASS)?;
    // SAFETY: `page_cell` checked the window is a prompt, and only
    // `prompt_text` creates those, through `Modal::run` with a
    // `RefCell<Prompt>` that outlives the window.
    borrow_page(unsafe { cell.cast::<std::cell::RefCell<Prompt>>().as_ref() }, f)
}

/// Control ids in the prompt window.
const PROMPT_EDIT_ID: i32 = 1000;
const PROMPT_OK_ID: i32 = IDOK.0;
const PROMPT_CANCEL_ID: i32 = IDCANCEL.0;

/// Run a nested message loop until the window is destroyed.
pub(crate) fn run_nested_loop(hwnd: HWND) {
    // SAFETY: MSG is plain data (integers and handles), for which all zero
    // bytes is a valid value.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: the loop only fills and reads the local MSG, which GetMessageW
    // wrote before it is passed on; `hwnd` is taken by value and IsWindow
    // ends the loop once it is gone.
    unsafe {
        while IsWindow(hwnd).as_bool() {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                if r.0 == 0 {
                    PostQuitMessage(msg.wParam.0 as i32);
                }
                break;
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// The prompt window's procedure.
///
/// # Safety
///
/// Called by Windows for a window of `PROMPT_CLASS`, with a message's
/// genuine parameters.
unsafe extern "system" fn prompt_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    match msg {
        WM_CREATE => {
            // SAFETY: this is WM_CREATE, so the LPARAM is this window's
            // CREATESTRUCTW, as `adopt_page` requires.
            let instance = unsafe { adopt_page(hwnd, _lparam) };
            let Some((label, initial)) = with_prompt(hwnd, |p| (p.label.clone(), p.initial.clone())) else {
                return LRESULT(-1);
            };
            let label = PCWSTR(label.as_ptr());
            // Add the label, the edit, and the two buttons.
            // SAFETY: every class and text is a `w!` literal, null, or
            // `label`, a NUL-terminated copy of the page's label that lives
            // to the end of this arm.
            unsafe {
                create_prompt_child(
                    instance,
                    hwnd,
                    w!("STATIC"),
                    label,
                    WINDOW_STYLE(CHILD_LABEL),
                    12,
                    12,
                    330,
                    18,
                    0,
                );
                create_prompt_child(
                    instance,
                    hwnd,
                    w!("EDIT"),
                    PCWSTR::null(),
                    WINDOW_STYLE(CHILD_EDIT),
                    12,
                    38,
                    330,
                    24,
                    PROMPT_EDIT_ID,
                );
                create_prompt_child(
                    instance,
                    hwnd,
                    w!("BUTTON"),
                    w!("OK"),
                    WINDOW_STYLE(CHILD_BUTTON),
                    186,
                    78,
                    72,
                    28,
                    PROMPT_OK_ID,
                );
                create_prompt_child(
                    instance,
                    hwnd,
                    w!("BUTTON"),
                    w!("Cancel"),
                    WINDOW_STYLE(CHILD_BUTTON),
                    266,
                    78,
                    76,
                    28,
                    PROMPT_CANCEL_ID,
                );
            }
            crate::theme::theme_dialog(hwnd);
            // Pre-fill the edit with the suggested text.
            let wide = wide(&initial);
            // SAFETY: calls on the prompt's own edit, a stale handle makes
            // them fail; `wide` is NUL-terminated and outlives the call, and
            // EM_SETSEL takes positions by value.
            unsafe {
                if let Ok(edit) = GetDlgItem(hwnd, PROMPT_EDIT_ID) {
                    let _ = SetWindowTextW(edit, PCWSTR(wide.as_ptr()));
                    let _ = SetFocus(edit);
                    // Select everything, so typing replaces the suggestion.
                    SendMessageW(edit, EM_SETSEL,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(-1),
                    );
                }
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            crate::theme::theme_dialog(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => crate::theme::erase_dialog(hwnd, windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut _)),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, COLOR_WINDOW, HDC};
            let background = if msg == WM_CTLCOLOREDIT { COLOR_WINDOW } else { COLOR_BTNFACE };
            crate::theme::control_colors(HDC(wparam.0 as *mut _), background, false)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            if id == PROMPT_OK_ID {
                // SAFETY: looks up the prompt's own edit by id.
                if let Ok(edit) = unsafe { GetDlgItem(hwnd, PROMPT_EDIT_ID) } {
                    let mut buf = vec![0u16; MAX_PATH_UNITS];
                    // SAFETY: WM_GETTEXT writes at most WPARAM units, NUL
                    // included, and WPARAM is the buffer's length.
                    unsafe {
                        SendMessageW(
                            edit,
                            WM_GETTEXT,
                            windows::Win32::Foundation::WPARAM(buf.len()),
                            LPARAM(buf.as_mut_ptr() as isize),
                        );
                    }
                    let len = buf.iter().position(|c| *c == 0).unwrap_or(0);
                    let typed = String::from_utf16_lossy(&buf[..len]);
                    with_prompt(hwnd, |p| p.typed = Some(typed));
                }
                // SAFETY: destroys this window, from its own procedure on
                // its own thread; nothing here uses it afterwards.
                let _ = unsafe { DestroyWindow(hwnd) };
            } else if id == PROMPT_CANCEL_ID {
                // SAFETY: as above.
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: destroys this window, from its own procedure on its own
            // thread; nothing here uses it afterwards.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        // SAFETY: passes this message's own parameters on unchanged.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, _lparam) },
    }
}

/// Create one child control of the prompt window.
///
/// # Safety
///
/// `class` and `text` are null or point to NUL-terminated UTF-16 strings
/// that stay alive until this returns (`class` must not be null).
#[allow(clippy::too_many_arguments)]
unsafe fn create_prompt_child(
    instance: HINSTANCE,
    parent: HWND,
    class: PCWSTR,
    text: PCWSTR,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
) {
    // SAFETY: the strings are valid, as the caller promises; the HMENU is a
    // child id and no creation data is passed.
    let _ = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            text,
            style,
            x,
            y,
            w,
            h,
            parent,
            HMENU(id as *mut _),
            instance,
            None,
        )
    };
}

/// A dialog's window procedure, as Windows calls it.
pub(crate) type WindowProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

/// A modal dialog: its window class, caption and styles (A10). [`Modal::run`]
/// registers the class, creates the window over its owner with a page of
/// state, and runs the modal loop until the window is destroyed. The window
/// procedure reaches the page through [`page_cell`], behind a `RefCell`, so a
/// message that arrives while the page is borrowed (a nested dialog's loop
/// dispatching to this one) is caught instead of handed a second `&mut`.
pub(crate) struct Modal<'a> {
    /// The window class's name, which [`page_cell`] checks.
    pub(crate) class: &'static str,
    pub(crate) title: &'a str,
    pub(crate) style: WINDOW_STYLE,
    pub(crate) ex_style: WINDOW_EX_STYLE,
    pub(crate) background: SYS_COLOR_INDEX,
    pub(crate) proc: WindowProc,
    /// The window's first position and size; most dialogs place themselves
    /// once their controls are built.
    pub(crate) bounds: (i32, i32, i32, i32),
    /// Run on each message before the dialog manager sees it; true when it
    /// handled the message.
    pub(crate) pretranslate: Option<fn(HWND, &MSG) -> bool>,
}

impl Modal<'_> {
    /// Show the dialog over `owner` with `page` as its state and return the
    /// page once the window is gone. `prepare` runs after the window exists
    /// and before it is shown, to place it and build what `WM_CREATE` did
    /// not, and names the control to focus once it is shown. An error from
    /// it, or from creating the window, closes the dialog unshown and is
    /// returned with the page.
    pub(crate) fn run<P>(
        &self,
        owner: HWND,
        page: P,
        prepare: impl FnOnce(HWND) -> windows::core::Result<Option<HWND>>,
    ) -> (P, windows::core::Result<()>) {
        let cell = std::cell::RefCell::new(page);
        let (class, title) = (wide(self.class), wide(self.title));
        // SAFETY: the class names a window procedure of the right signature;
        // registering it again is harmless. `class` and `title` are
        // NUL-terminated locals that outlive every call given them. The window is
        // given a pointer to `cell`, which lives until after the window is
        // destroyed below, so `page_cell` never sees it dangle. Every call is
        // on this thread, the one that owns the windows.
        let result = unsafe {
            (|| {
                let module = GetModuleHandleW(None)?;
                let _ = RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(self.proc),
                    hInstance: module.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hbrBackground: GetSysColorBrush(self.background),
                    lpszClassName: PCWSTR(class.as_ptr()),
                    ..Default::default()
                });
                let (x, y, width, height) = self.bounds;
                let hwnd = CreateWindowExW(
                    self.ex_style,
                    PCWSTR(class.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    self.style,
                    x,
                    y,
                    width,
                    height,
                    owner,
                    None,
                    module,
                    Some((&raw const cell).cast()),
                )?;
                let ready = prepare(hwnd);
                if let Ok(focus) = ready {
                    let _ = EnableWindow(owner, false);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    if let Some(focus) = focus {
                        let _ = SetFocus(focus);
                    }
                    let mut msg = MSG::default();
                    while IsWindow(hwnd).as_bool() {
                        let r = GetMessageW(&mut msg, None, 0, 0);
                        if r.0 <= 0 {
                            if r.0 == 0 {
                                PostQuitMessage(msg.wParam.0 as i32);
                            }
                            break;
                        }
                        if self.pretranslate.is_some_and(|hook| hook(hwnd, &msg)) {
                            continue;
                        }
                        if !IsDialogMessageW(hwnd, &msg).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    let _ = EnableWindow(owner, true);
                    let _ = SetActiveWindow(owner);
                }
                if IsWindow(hwnd).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
                ready.map(|_| ())
            })()
        };
        (cell.into_inner(), result)
    }
}

/// Keep the page pointer [`Modal::run`] passed in, on `WM_NCCREATE` or
/// `WM_CREATE`, and return the module the window belongs to.
///
/// # Safety
///
/// `l` is the `LPARAM` of the `WM_NCCREATE` or `WM_CREATE` message `hwnd` is
/// handling, so it points to that window's `CREATESTRUCTW`.
pub(crate) unsafe fn adopt_page(hwnd: HWND, l: LPARAM) -> HINSTANCE {
    // SAFETY: the caller passes the creation message's LPARAM.
    unsafe {
        let create = &*(l.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        create.hInstance
    }
}

/// The page of a window [`Modal::run`] created with class `class`, as an
/// untyped pointer; `None` for any other window, or before `adopt_page`.
/// Checking the class is what lets a dialog cast the pointer back: only
/// `Modal::run` creates windows of a dialog's class, and it always passes
/// that dialog's page.
pub(crate) fn page_cell(hwnd: HWND, class: &str) -> Option<std::ptr::NonNull<std::ffi::c_void>> {
    let mut name = [0u16; 64];
    // SAFETY: both calls only read the window's class and its user data into
    // a local buffer, and fail harmlessly for a stale handle.
    unsafe {
        let len = usize::try_from(GetClassNameW(hwnd, &mut name)).ok()?;
        if !name[..len].iter().copied().eq(class.encode_utf16()) {
            return None;
        }
        std::ptr::NonNull::new(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut std::ffi::c_void)
    }
}

/// Run `f` on a dialog's page. A message that arrives while the page is
/// already borrowed, which means a call further up this thread's stack is
/// inside `f`, is logged and skipped rather than given a second `&mut`.
pub(crate) fn borrow_page<P, R>(cell: &std::cell::RefCell<P>, f: impl FnOnce(&mut P) -> R) -> Option<R> {
    match cell.try_borrow_mut() {
        Ok(mut page) => Some(f(&mut page)),
        Err(_) => {
            underpass_log::warn!("a dialog message arrived while its page was in use, and was skipped");
            None
        }
    }
}

/// A NUL-terminated UTF-16 string.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_info_hash_becomes_a_magnet_uri() {
        // People copy a 40-hex hash out of a browser, not the whole link.
        let out = expand_magnet("c12fe1c06bba254a9dc9f519b335aa7c1367a88a");
        assert_eq!(
            out,
            "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a"
        );
        // And the result parses.
        let parsed = underpass_core::torrent::parse_magnet(&out).unwrap();
        assert!(parsed.info_hash.is_some());
    }

    #[test]
    fn a_full_magnet_is_passed_through() {
        let uri = "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=x";
        assert_eq!(expand_magnet(uri), uri);
    }

    #[test]
    fn a_wrong_length_string_is_left_alone() {
        // Not 40 hex digits, so it is passed through for the parser to reject
        // with a clear message rather than being silently mangled.
        assert_eq!(expand_magnet("not-a-hash"), "not-a-hash");
        assert_eq!(expand_magnet("abc"), "abc");
    }

    #[test]
    fn uppercase_hex_is_accepted() {
        let out = expand_magnet("C12FE1C06BBA254A9DC9F519B335AA7C1367A88A");
        assert!(out.starts_with("magnet:?xt=urn:btih:"));
    }

    #[test]
    fn surrounding_whitespace_is_ignored() {
        let out = expand_magnet("  c12fe1c06bba254a9dc9f519b335aa7c1367a88a  ");
        assert!(out.starts_with("magnet:"));
    }

    #[test]
    fn the_default_folder_is_absolute_or_dot() {
        let d = default_download_dir();
        assert!(!d.is_empty());
        // The shell returns an absolute path such as "C:\Users\me\Downloads".
        assert!(
            PathBuf::from(&d).is_absolute() || d == ".",
            "the default folder is an absolute path: {d}"
        );
    }


    #[test]
    fn a_dialog_result_exposes_its_path() {
        let r = DialogResult::Chosen(PathBuf::from(r"C:\x"));
        assert_eq!(r.path(), Some(std::path::Path::new(r"C:\x")));
        assert!(!r.is_cancelled());
        assert!(DialogResult::Cancelled.is_cancelled());
        assert!(DialogResult::Cancelled.path().is_none());
    }
}












