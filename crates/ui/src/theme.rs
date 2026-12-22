//! Windows app colour preference and the shared Win32 palette.

use std::sync::OnceLock;
use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::{Dwm::*, Gdi::*};
use windows::Win32::System::{
    LibraryLoader::{GetProcAddress, LoadLibraryW},
    Registry::{
        RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    },
    Threading::GetCurrentThreadId,
};
use windows::Win32::UI::{
    Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
    Controls::SetWindowTheme,
    Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
    WindowsAndMessaging::*,
};

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16))
}

thread_local! {
    static HIGH_CONTRAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DARK_THEME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn high_contrast() -> bool {
    HIGH_CONTRAST.get()
}

pub(crate) fn dark_theme() -> bool {
    DARK_THEME.get()
}

/// The theme chosen in Settings: 0 follows Windows, 1 is light, 2 is dark.
static THEME_CHOICE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Use the theme chosen in Settings from the next [`refresh_theme`]. True
/// when the choice changed.
pub(crate) fn set_theme_choice(choice: underpass_model::ThemeChoice) -> bool {
    use underpass_model::ThemeChoice;
    let value = match choice {
        ThemeChoice::System => 0,
        ThemeChoice::Light => 1,
        ThemeChoice::Dark => 2,
    };
    THEME_CHOICE.swap(value, std::sync::atomic::Ordering::Relaxed) != value
}

pub(crate) fn refresh_theme(hwnd: HWND) {
    let mut high_contrast = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETHIGHCONTRAST writes one HIGHCONTRASTW, and the pointer
    // is to a local HIGHCONTRASTW whose size is passed and set in cbSize.
    let contrast_enabled = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            high_contrast.cbSize,
            Some((&raw mut high_contrast).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
        && high_contrast.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0;
    let mut light = 1u32;
    let mut size = std::mem::size_of_val(&light) as u32;
    // SAFETY: RRF_RT_REG_DWORD writes at most `size` bytes, which is the size
    // of the local u32 the data pointer points to; the names are `w!` literals.
    let setting = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut light).cast()),
            Some(&mut size),
        )
    };
    // High contrast always wins: its colours come from the system.
    let wants_dark = match THEME_CHOICE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => setting.is_ok() && light == 0,
    };
    HIGH_CONTRAST.set(contrast_enabled);
    let dark = wants_dark && !contrast_enabled;
    if DARK_THEME.replace(dark) != dark {
        if let Some(api) = native_theme() {
            // SAFETY: `native_theme` only resolves these ordinals on builds
            // 18362 and later, where they have exactly these signatures; they
            // take no pointers.
            unsafe {
                (api.refresh_policy)();
                // Use the preference we just read. Native menus can otherwise
                // keep the old cached process preference after a live change.
                (api.set_mode)(if dark { 2 } else { 3 });
                (api.flush_menus)();
            }
        }
    }
    if let Some(api) = native_theme() {
        // SAFETY: ordinal 133 has this signature on the builds `native_theme`
        // accepts; it takes the window handle by value and fails for a stale one.
        unsafe { (api.allow_window)(hwnd, dark) };
    }

    let enabled = BOOL::from(dark);
    // SAFETY: the attribute pointer is to a local BOOL whose size is passed,
    // as DWMWA_USE_IMMERSIVE_DARK_MODE expects; both calls take `hwnd` by
    // value and fail for a stale handle.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const enabled).cast(),
            std::mem::size_of_val(&enabled) as u32,
        );
        let _ = windows::Win32::Graphics::Gdi::RedrawWindow(
            hwnd,
            None,
            None,
            windows::Win32::Graphics::Gdi::RDW_INVALIDATE
                | windows::Win32::Graphics::Gdi::RDW_ALLCHILDREN,
        );
    }
}

pub(crate) fn win_color(index: SYS_COLOR_INDEX) -> COLORREF {
    if dark_theme() {
        match index {
            COLOR_WINDOW => return rgb(30, 31, 34),
            COLOR_WINDOWTEXT => return rgb(239, 240, 242),
            COLOR_BTNFACE => return rgb(39, 41, 45),
            COLOR_BTNSHADOW => return rgb(78, 81, 88),
            COLOR_GRAYTEXT => return rgb(164, 168, 176),
            COLOR_HIGHLIGHT => return rgb(40, 82, 128),
            COLOR_HIGHLIGHTTEXT => return rgb(255, 255, 255),
            _ => {}
        }
    }
    // SAFETY: GetSysColor takes an index by value and reads no memory of ours.
    COLORREF(unsafe { GetSysColor(index) })
}

pub(crate) fn theme_brush(hdc: HDC, index: SYS_COLOR_INDEX) -> HBRUSH {
    if !dark_theme() {
        // SAFETY: returns a system-owned brush for an index; no pointers.
        return unsafe { GetSysColorBrush(index) };
    }
    // SAFETY: the DC is taken by value (a stale one makes SetDCBrushColor
    // fail), and the stock DC brush is system-owned and never deleted.
    unsafe {
        SetDCBrushColor(hdc, win_color(index));
        HBRUSH(GetStockObject(DC_BRUSH).0)
    }
}

struct NativeTheme {
    allow_window: unsafe extern "system" fn(HWND, bool) -> bool,
    flush_menus: unsafe extern "system" fn(),
    refresh_policy: unsafe extern "system" fn(),
    set_mode: unsafe extern "system" fn(i32) -> i32,
}

fn native_theme() -> Option<&'static NativeTheme> {
    static API: OnceLock<Option<NativeTheme>> = OnceLock::new();
    API.get_or_init(|| {
        // On older Windows releases ordinal 135 has a different signature.
        let mut build = [0u16; 16];
        let mut size = std::mem::size_of_val(&build) as u32;
        // SAFETY: `size` is the byte size of `build`, so RegGetValueW writes
        // within it (and fails if the value does not fit).
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                w!("CurrentBuildNumber"),
                RRF_RT_REG_SZ,
                None,
                Some(build.as_mut_ptr().cast()),
                Some(&mut size),
            )
        }
        .ok()
        .ok()?;
        let end = build.iter().position(|&c| c == 0)?;
        if String::from_utf16_lossy(&build[..end])
            .parse::<u32>()
            .ok()?
            < 18362
        {
            return None;
        }

        // UxTheme's process opt-in lets Windows theme native popup menus and
        // shell dialogs. Resolve it at runtime so unsupported builds fall back.
        // SAFETY: uxtheme.dll is never unloaded, so the addresses stay valid
        // for the process. The PCSTRs are ordinals (values below 0x10000), as
        // GetProcAddress allows. On build 18362 and later, checked above,
        // ordinals 104, 133, 135 and 136 are RefreshImmersiveColorPolicyState,
        // AllowDarkModeForWindow, SetPreferredAppMode and FlushMenuThemes, with
        // the signatures they are transmuted to here.
        let theme = unsafe {
            let module = LoadLibraryW(w!("uxtheme.dll")).ok()?;
            let refresh_policy = GetProcAddress(module, PCSTR(104usize as *const u8))?;
            let allow_window = GetProcAddress(module, PCSTR(133usize as *const u8))?;
            let preferred_mode = GetProcAddress(module, PCSTR(135usize as *const u8))?;
            let flush_menus = GetProcAddress(module, PCSTR(136usize as *const u8))?;
            let set_mode: unsafe extern "system" fn(i32) -> i32 =
                std::mem::transmute(preferred_mode);
            let allow_window: unsafe extern "system" fn(HWND, bool) -> bool =
                std::mem::transmute(allow_window);
            let flush_menus: unsafe extern "system" fn() = std::mem::transmute(flush_menus);
            let refresh_policy: unsafe extern "system" fn() =
                std::mem::transmute(refresh_policy);
            set_mode(1); // AllowDark follows Windows' app preference.
            NativeTheme {
                allow_window,
                flush_menus,
                refresh_policy,
                set_mode,
            }
        };
        Some(theme)
    })
    .as_ref()
}

pub(crate) fn menu_bar_brush() -> HBRUSH {
    static DARK_BRUSH: OnceLock<usize> = OnceLock::new();
    if dark_theme() {
        HBRUSH(
            *DARK_BRUSH.get_or_init(|| {
                // SAFETY: creates a brush from a colour value; it is kept for
                // the life of the process and never deleted.
                unsafe { CreateSolidBrush(win_color(COLOR_BTNFACE)) }.0 as usize
            }) as *mut _,
        )
    } else {
        // SAFETY: returns a system-owned brush for an index; no pointers.
        unsafe { GetSysColorBrush(COLOR_BTNFACE) }
    }
}

pub(crate) fn control_colors(dc: HDC, background: SYS_COLOR_INDEX, muted: bool) -> LRESULT {
    let text = win_color(if muted {
        COLOR_GRAYTEXT
    } else {
        COLOR_WINDOWTEXT
    });
    // SAFETY: both calls take the DC by value and only set its colours; a
    // stale DC makes them fail.
    unsafe {
        SetTextColor(dc, text);
        SetBkColor(dc, win_color(background));
    }
    LRESULT(theme_brush(dc, background).0 as isize)
}

pub(crate) fn erase_dialog(hwnd: HWND, dc: HDC) -> LRESULT {
    let mut rect = RECT::default();
    // SAFETY: GetClientRect writes one RECT into a local; FillRect reads it
    // back. The window and DC are taken by value and a stale one makes the
    // calls fail, not misbehave.
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
        FillRect(dc, &rect, theme_brush(dc, COLOR_BTNFACE));
    }
    LRESULT(1)
}

pub(crate) fn theme_dialog(hwnd: HWND) {
    refresh_theme(hwnd);
    /// # Safety
    ///
    /// Called by EnumChildWindows with a child window's handle; the LPARAM
    /// is unused.
    unsafe extern "system" fn child(hwnd: HWND, _: LPARAM) -> BOOL {
        let mut class = [0u16; 24];
        // SAFETY: GetClassNameW writes at most `class.len()` units, the
        // length the slice passes.
        let len = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
        if let Some(api) = native_theme() {
            // SAFETY: ordinal 133 has this signature on the builds
            // `native_theme` accepts; it takes the handle by value.
            unsafe { (api.allow_window)(hwnd, dark_theme()) };
        }
        let name = String::from_utf16_lossy(&class[..len]);
        let theme = if ["Button", "Edit", "ListBox"]
            .iter()
            .any(|class| name.eq_ignore_ascii_case(class))
        {
            Some(if dark_theme() {
                w!("DarkMode_Explorer")
            } else {
                PCWSTR::null()
            })
        } else if name.eq_ignore_ascii_case("ComboBox") {
            Some(if dark_theme() {
                w!("DarkMode_CFD")
            } else {
                PCWSTR::null()
            })
        } else {
            None
        };
        if let Some(theme) = theme {
            // SAFETY: the theme name is a `w!` literal or null, as
            // SetWindowTheme accepts; the handle is taken by value.
            let _ = unsafe { SetWindowTheme(hwnd, theme, PCWSTR::null()) };
        }
        BOOL(1)
    }
    // SAFETY: `child` has the WNDENUMPROC signature and ignores its LPARAM;
    // EnumChildWindows fails for a stale parent handle.
    let _ = unsafe { EnumChildWindows(hwnd, Some(child), LPARAM(0)) };
}

/// Apply the shared palette to the native message box while retaining its
/// accessible controls, system icons and keyboard/default-button behavior.
///
/// # Safety
///
/// `body` and `title` point to NUL-terminated UTF-16 strings that stay alive
/// until this returns.
pub(crate) unsafe fn message_box(
    owner: HWND,
    body: PCWSTR,
    title: PCWSTR,
    style: MESSAGEBOX_STYLE,
) -> MESSAGEBOX_RESULT {
    // SAFETY: the hook is a HOOKPROC for this thread only and is removed
    // before returning; `body` and `title` are valid strings, as the caller
    // promises.
    unsafe {
        let hook = SetWindowsHookExW(WH_CBT, Some(message_box_hook), None, GetCurrentThreadId());
        let result = MessageBoxW(owner, body, title, style);
        if let Ok(hook) = hook {
            let _ = UnhookWindowsHookEx(hook);
        }
        result
    }
}

/// # Safety
///
/// Called by Windows as this thread's WH_CBT hook with a hook's genuine
/// parameters.
unsafe extern "system" fn message_box_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        // For HCBT_ACTIVATE the WPARAM is the window being activated.
        let hwnd = HWND(w.0 as *mut _);
        let mut class = [0u16; 16];
        // SAFETY: GetClassNameW writes at most `class.len()` units; the
        // subclass proc has the SUBCLASSPROC signature and keeps no data.
        unsafe {
            let len = GetClassNameW(hwnd, &mut class) as usize;
            if class[..len].iter().copied().eq("#32770".encode_utf16()) {
                let _ = SetWindowSubclass(hwnd, Some(message_box_proc), 1, 0);
                theme_dialog(hwnd);
            }
        }
    }
    // SAFETY: passes this hook's own parameters on unchanged.
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// # Safety
///
/// Called by Windows for a message box subclassed in `message_box_hook`,
/// with a message's genuine parameters.
unsafe extern "system" fn message_box_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    match msg {
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            theme_dialog(hwnd);
        }
        WM_PAINT if dark_theme() => {
            // SAFETY: the message's own parameters go to the default
            // painter; the DC got here is released before returning.
            unsafe {
                let result = DefSubclassProc(hwnd, msg, w, l);
                // The native message box paints its button strip independently
                // of WM_CTLCOLORDLG. Repaint the areas outside the child controls
                // after the default painter has finished.
                let dc = GetDCEx(hwnd, None, DCX_CACHE | DCX_CLIPCHILDREN);
                if !dc.is_invalid() {
                    erase_dialog(hwnd, dc);
                    ReleaseDC(hwnd, dc);
                }
                return result;
            }
        }
        WM_ERASEBKGND => return erase_dialog(hwnd, HDC(w.0 as *mut _)),
        WM_CTLCOLORDLG | WM_CTLCOLORSTATIC => {
            return control_colors(HDC(w.0 as *mut _), COLOR_BTNFACE, false)
        }
        WM_NCDESTROY => {
            // SAFETY: removes the subclass this proc was installed as, by id.
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(message_box_proc), id) };
        }
        _ => {}
    }
    // SAFETY: passes this message's own parameters on unchanged.
    unsafe { DefSubclassProc(hwnd, msg, w, l) }
}
