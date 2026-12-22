//! Plugin secrets sealed with DPAPI, to the signed-in Windows user.
//!
//! A WireGuard configuration holds a private key. Kept in the clear in the
//! database, any program that can read the file has it; sealed, the
//! database alone is not enough: it opens only as the same user on the same
//! machine.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// Seal `plain` to the current user.
pub(super) fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(plain)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `plain`, which outlives the call and is only
    // read; `output` is written by the call and released by `take` below.
    unsafe { CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }
        .map_err(|e| format!("could not seal the setting: {e}"))?;
    Ok(take(output))
}

/// Open what [`protect`] sealed.
pub(super) fn unprotect(sealed: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(sealed)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`.
    unsafe { CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }
        .map_err(|e| format!("could not open the sealed setting (saved by another Windows user?): {e}"))?;
    Ok(take(output))
}

fn blob(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB, String> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).map_err(|_| "the setting is too large to seal")?,
        // DPAPI takes a mutable pointer but only reads its input.
        pbData: data.as_ptr().cast_mut(),
    })
}

/// Copy out a buffer DPAPI allocated, and free it.
fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if output.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: DPAPI returned `cbData` bytes at `pbData`, allocated with
    // LocalAlloc; they are copied before the one LocalFree.
    unsafe {
        let data = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData.cast()));
        data
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_sealed_value_opens_again_and_is_not_clear_text() {
        let plain = b"[Interface]\nPrivateKey = yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=\n";
        let sealed = super::protect(plain).unwrap();
        assert!(!sealed.windows(10).any(|w| w == b"PrivateKey"));
        assert_eq!(super::unprotect(&sealed).unwrap(), plain);
        let mut damaged = sealed.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        assert!(super::unprotect(&damaged).is_err(), "a damaged value is refused");
    }
}
