//! Starting with Windows: the current user's Run entry in the registry.
//!
//! The registry is the only record of the choice, because Task Manager and
//! Windows Settings change it too.

use underpass_model::StartWithWindows;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY,
    RRF_RT_REG_SZ,
};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
/// Where Task Manager and Windows Settings turn a Run entry off.
const APPROVED: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const NAME: PCWSTR = w!("Underpass");
/// The flag that starts the window in the notification area.
const TRAY_FLAG: &str = " --tray";

/// The command Windows runs for `start`, or `None` for no entry.
fn command(exe: &str, start: StartWithWindows) -> Option<String> {
    match start {
        StartWithWindows::Off => None,
        StartWithWindows::Window => Some(format!("\"{exe}\"")),
        StartWithWindows::Tray => Some(format!("\"{exe}\"{TRAY_FLAG}")),
    }
}

/// What a Run entry says. `approved` is the entry's state in
/// StartupApproved, whose first byte is odd when the user turned it off.
fn choice(command: Option<&str>, approved: Option<u8>) -> StartWithWindows {
    match command {
        Some(_) if approved.is_some_and(|state| state & 1 == 1) => StartWithWindows::Off,
        Some(command) if command.trim_end().ends_with(TRAY_FLAG) => StartWithWindows::Tray,
        Some(_) => StartWithWindows::Window,
        None => StartWithWindows::Off,
    }
}

fn read_command(key: PCWSTR) -> Option<String> {
    let mut text = [0u16; 2048];
    let mut size = std::mem::size_of_val(&text) as u32;
    // SAFETY: `size` is the byte size of `text`, so the call writes within
    // it; the names are NUL-terminated.
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key, NAME, RRF_RT_REG_SZ, None, Some(text.as_mut_ptr().cast()), Some(&mut size))
    };
    if read.is_err() {
        return None;
    }
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    Some(String::from_utf16_lossy(&text[..end]))
}

fn read_approved() -> Option<u8> {
    let mut state = [0u8; 64];
    let mut size = state.len() as u32;
    // SAFETY: `size` is the byte size of `state`, so the call writes within
    // it; the names are static NUL-terminated strings.
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, APPROVED, NAME, RRF_RT_REG_BINARY, None, Some(state.as_mut_ptr().cast()), Some(&mut size))
    };
    (read.is_ok() && size > 0).then_some(state[0])
}

fn write_command(key: PCWSTR, command: &str) -> Result<(), String> {
    let text: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `text` is NUL-terminated and alive for the call, and the length
    // given is its size in bytes; the names are NUL-terminated.
    let written = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, key, NAME, REG_SZ.0, Some(text.as_ptr().cast()), (text.len() * 2) as u32)
    };
    outcome(written)
}

/// Delete the entry under `key`; one that is not there is no error.
fn delete(key: PCWSTR) -> Result<(), String> {
    // SAFETY: both names are NUL-terminated strings, only read by the call.
    let deleted = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, NAME) };
    if deleted == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    outcome(deleted)
}

fn outcome(code: WIN32_ERROR) -> Result<(), String> {
    code.ok().map_err(|e| e.message())
}

/// Whether, and how, Windows starts Underpass now.
pub(crate) fn current() -> StartWithWindows {
    choice(read_command(RUN).as_deref(), read_approved())
}

/// Make Windows start this executable as `start` says.
pub(crate) fn apply(start: StartWithWindows) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    match command(&exe.display().to_string(), start) {
        Some(command) => {
            write_command(RUN, &command)?;
            // Turned off in Task Manager, the entry would be ignored.
            delete(APPROVED)
        }
        None => delete(RUN),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_command_says_how_to_start() {
        let exe = r"C:\Program Files\Underpass\underpass.exe";
        assert_eq!(command(exe, StartWithWindows::Off), None);
        assert_eq!(command(exe, StartWithWindows::Tray).unwrap(), r#""C:\Program Files\Underpass\underpass.exe" --tray"#);
        for start in StartWithWindows::ALL {
            assert_eq!(choice(command(exe, start).as_deref(), None), start);
            assert_eq!(choice(command(exe, start).as_deref(), Some(2)), start);
            assert_eq!(choice(command(exe, start).as_deref(), Some(3)), StartWithWindows::Off);
        }
    }

    /// Under a key of the test's own, not the real Run key.
    #[test]
    fn an_entry_can_be_written_read_and_deleted() {
        use windows::Win32::System::Registry::RegDeleteKeyW;
        let key: Vec<u16> = format!("Software\\UnderpassTest{}", std::process::id()).encode_utf16().chain(Some(0)).collect();
        let key = PCWSTR(key.as_ptr());
        assert_eq!(read_command(key), None);
        assert_eq!(delete(key), Ok(()), "nothing to delete is fine");
        write_command(key, "\"C:\\a b.exe\" --tray").unwrap();
        assert_eq!(read_command(key).as_deref(), Some("\"C:\\a b.exe\" --tray"));
        delete(key).unwrap();
        assert_eq!(read_command(key), None);
        // SAFETY: removes the test's own, now empty, key by name.
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key) };
    }
}
