//! The Win32 calls the piece store needs that the standard library does not
//! offer, and the user's Downloads folder. This is one of the blocks NFR-45 lists; nothing else in
//! `underpass-disk` is `unsafe`.

use std::fs::File;
use std::path::Path;

/// Mark a file sparse, so a write far past its end does not make NTFS
/// zero-fill everything before it (FR-63). False when the volume does not
/// support sparse files (FAT32, exFAT), which is harmless: the file is then
/// an ordinary one.
pub(crate) fn set_sparse(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows::Win32::System::IO::DeviceIoControl;

    let handle = HANDLE(file.as_raw_handle());
    let mut returned = 0u32;
    // SAFETY: `handle` is borrowed from `file`, which outlives the call. The
    // control code takes no input or output buffer (a null input means "set
    // sparse"), the byte count points at a live local, and the call is
    // synchronous (no OVERLAPPED), so nothing is kept after it returns.
    unsafe {
        DeviceIoControl(handle, FSCTL_SET_SPARSE, None, 0, None, 0, Some(&mut returned), None).is_ok()
    }
}

/// Bytes the current user may still write on the volume holding `path`, or
/// `None` when it cannot be read. `path` must exist; the caller passes the
/// nearest existing ancestor.
pub(crate) fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that lives across the
    // call, and the one output pointer is to a live local; the other two
    // outputs are not asked for.
    let ok = unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) };
    ok.is_ok().then_some(available)
}

/// The user's Downloads folder from the shell, or `None` when the shell does
/// not know it.
///
/// `SHGetKnownFolderPath` hands back a **wide** string, so it is decoded as
/// UTF-16 rather than UTF-8. Reading it as UTF-8 truncates at the first
/// non-ASCII byte, which on a Windows path is almost immediately.
pub(crate) fn downloads_folder() -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};
    // SAFETY: the returned pointer is CoTaskMem-allocated and is freed here on
    // every path, including the error path.
    unsafe {
        let ptr = SHGetKnownFolderPath(&FOLDERID_Downloads, Default::default(), None).ok()?;
        if ptr.0.is_null() {
            return None;
        }
        // Walk the wide string to its NUL terminator.
        let mut len = 0usize;
        while *ptr.0.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr.0, len);
        let text = String::from_utf16_lossy(slice);
        // The shell allocated this, so the caller frees it.
        CoTaskMemFree(Some(ptr.0 as *const _));
        Some(text)
    }
}
