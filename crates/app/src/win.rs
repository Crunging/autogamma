//! Small Win32 conveniences shared by the rest of the app.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use autogamma_core::Hwnd;
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{GUID, Owned};

/// A NUL-terminated UTF-16 copy of `s`.
#[must_use]
pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// The string in `buf` up to its first NUL (or the whole buffer).
#[must_use]
pub fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Copies `s` into a fixed-size UTF-16 field, truncating at a character boundary (never half a
/// surrogate pair) and always NUL-terminating.
pub fn copy_wide(dst: &mut [u16], s: &str) {
    let Some(room) = dst.len().checked_sub(1) else { return };
    let mut n = 0;
    for c in s.chars() {
        let mut buf = [0; 2];
        let units = c.encode_utf16(&mut buf);
        if n + units.len() > room {
            break;
        }
        dst[n..n + units.len()].copy_from_slice(units);
        n += units.len();
    }
    dst[n] = 0;
}

#[must_use]
pub fn to_hwnd(hwnd: Hwnd) -> HWND {
    // Window handles are 32-bit values; zero-extension is what every API accepts.
    HWND(std::ptr::without_provenance_mut(usize::try_from(hwnd.0).unwrap_or(0)))
}

#[must_use]
pub fn from_hwnd(hwnd: HWND) -> Hwnd {
    Hwnd::from_raw(hwnd.0.addr() as u64)
}

/// Whether this process runs with an elevated (administrator) token.
#[must_use]
pub fn is_elevated() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: no preconditions; returns a pseudo handle that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is valid; `token` receives a new handle on success.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.is_err() {
        return false;
    }
    // SAFETY: OpenProcessToken succeeded, so we own `token`.
    let token = unsafe { Owned::new(token) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the size we pass.
    let ok = unsafe {
        GetTokenInformation(
            *token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_u32::<TOKEN_ELEVATION>(),
            &raw mut len,
        )
    };
    ok.is_ok() && elevation.TokenIsElevated != 0
}

/// `size_of::<T>()` as the `u32` Win32 structure-size fields want.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub const fn size_u32<T>() -> u32 {
    const { assert!(size_of::<T>() <= u32::MAX as usize) };
    size_of::<T>() as u32
}

/// A known folder such as `FOLDERID_RoamingAppData`.
pub fn known_folder(id: &GUID) -> std::io::Result<PathBuf> {
    // SAFETY: `id` is a valid GUID; on success we own the returned string and free it below.
    let path = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }?;
    // SAFETY: SHGetKnownFolderPath returned a valid NUL-terminated string.
    let result = unsafe { path.as_wide() }.to_vec();
    // SAFETY: allocated by the shell with CoTaskMemAlloc, freed exactly once.
    unsafe { CoTaskMemFree(Some(path.0.cast_const().cast())) };
    Ok(PathBuf::from(OsString::from_wide(&result)))
}

/// Local wall-clock time as `HH:MM:SS.mmm`.
#[must_use]
pub fn local_time() -> String {
    // SAFETY: no preconditions.
    let t = unsafe { GetLocalTime() };
    format!("{:02}:{:02}:{:02}.{:03}", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_round_trip_and_truncation() {
        assert_eq!(from_wide(&wide("héllo")), "héllo");
        let mut field = [0xFFFFu16; 4];
        copy_wide(&mut field, "abcdef");
        assert_eq!(from_wide(&field), "abc");
        assert_eq!(field[3], 0);
        // An emoji is two UTF-16 units; one that does not fit whole is left out.
        let mut field = [0xFFFFu16; 4];
        copy_wide(&mut field, "ab\u{1F600}");
        assert_eq!(from_wide(&field), "ab");
        assert_eq!(field[2], 0);
    }

    #[test]
    fn hwnd_conversion_keeps_low_32_bits() {
        let h = Hwnd::from_raw(0xFFFF_FFFF_0003_0596);
        assert_eq!(from_hwnd(to_hwnd(h)), Hwnd(0x3_0596));
    }
}
