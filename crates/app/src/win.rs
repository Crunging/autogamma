//! Small Win32 conveniences shared by the rest of the app.

use std::ffi::{OsString, c_void};
use std::marker::PhantomData;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use autogamma_core::Hwnd;
use autogamma_release::Version;
use windows::Win32::Foundation::{HANDLE, HLOCAL, HWND, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{GUID, HSTRING, Owned, w};

/// Makes every later `LoadLibrary` of a bare DLL name look in System32 only, never in the folder the
/// executable was started from (a Downloads folder, where anything can drop a DLL) or the current
/// directory. Called first thing in `main`; the static imports, loaded before `main`, are held to
/// System32 by the `/DEPENDENTLOADFLAG` the binaries are linked with (`build.rs`).
pub fn restrict_dll_search() {
    // SAFETY: no preconditions; LOAD_LIBRARY_SEARCH_SYSTEM32 is a valid flag. It only fails for an
    // invalid flag, and the process then keeps the default search order it would have had anyway.
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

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

/// The version an executable is stamped with (the product version in its version information), or
/// `None` if it carries no version information. Version information that is there but cannot be read
/// is an error: nothing tells what such a file is.
pub fn file_version(path: &Path) -> std::io::Result<Option<Version>> {
    /// `ERROR_RESOURCE_DATA_NOT_FOUND` to `ERROR_RESOURCE_LANG_NOT_FOUND`: the file has no resources,
    /// or none that is version information.
    const NO_SUCH_RESOURCE: std::ops::RangeInclusive<i32> = 1812..=1815;
    /// `VS_FIXEDFILEINFO::dwSignature`.
    const SIGNATURE: u32 = 0xFEEF_04BD;

    let path = HSTRING::from(path.as_os_str());
    // SAFETY: a valid path.
    let size = unsafe { GetFileVersionInfoSizeW(&path, None) };
    if size == 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(code) if NO_SUCH_RESOURCE.contains(&code) => Ok(None),
            _ => Err(error),
        };
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: `data` holds the `size` bytes the call writes.
    unsafe { GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()) }?;
    let mut value: *mut c_void = std::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: `data` is version information from GetFileVersionInfoW; both outputs are writable.
    let found = unsafe { VerQueryValueW(data.as_ptr().cast(), w!("\\"), &raw mut value, &raw mut length) };
    let damaged = || std::io::Error::new(std::io::ErrorKind::InvalidData, "damaged version information");
    if !found.as_bool() || value.is_null() || (length as usize) < size_of::<VS_FIXEDFILEINFO>() {
        return Err(damaged());
    }
    // SAFETY: VerQueryValueW points at a whole VS_FIXEDFILEINFO inside `data`, at any alignment.
    let fixed = unsafe { value.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
    if fixed.dwSignature != SIGNATURE {
        return Err(damaged());
    }
    Ok(Some(Version {
        major: fixed.dwProductVersionMS >> 16,
        minor: fixed.dwProductVersionMS & 0xFFFF,
        patch: fixed.dwProductVersionLS >> 16,
    }))
}

/// A self-relative security descriptor in memory from `LocalAlloc`, freed on drop.
#[derive(Debug)]
pub struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> std::io::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid SDDL string; `descriptor` receives a LocalAlloc'd buffer we free on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &raw mut descriptor,
                None,
            )
        }?;
        Ok(Self(descriptor))
    }

    /// Takes ownership of `descriptor`, such as one `GetSecurityInfo` returned.
    ///
    /// # Safety
    ///
    /// `descriptor` must be a valid security descriptor allocated with `LocalAlloc` and owned by no one
    /// else.
    #[must_use]
    pub const unsafe fn from_local(descriptor: PSECURITY_DESCRIPTOR) -> Self {
        Self(descriptor)
    }

    #[must_use]
    pub const fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated with LocalAlloc (see the constructors) and freed only here.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// COM on this thread, in a single-threaded apartment, for as long as it is held: what `ShellExecute`
/// asks of its callers, since what it opens may be a shell extension, which runs through COM. A thread
/// that already has COM keeps it as it was.
pub struct ComApartment {
    entered: bool,
    /// Left on the thread it was entered on.
    _thread: PhantomData<*const ()>,
}

impl ComApartment {
    #[must_use]
    pub fn sta() -> Self {
        // SAFETY: no preconditions; undone on drop if it succeeds (S_FALSE, already entered, included).
        let entered =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
        Self { entered, _thread: PhantomData }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.entered {
            // SAFETY: balances the CoInitializeEx that succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }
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
    fn com_is_entered_while_held_and_left_as_it_was() {
        use windows::Win32::System::Com::{
            APTTYPE, APTTYPE_MAINSTA, APTTYPE_MTA, APTTYPE_STA, APTTYPEQUALIFIER, APTTYPEQUALIFIER_NONE,
            COINIT_MULTITHREADED, CoGetApartmentType,
        };
        /// This thread's own apartment, if it entered one. The first single-threaded one in the
        /// process is its main one.
        fn apartment() -> Option<APTTYPE> {
            let (mut kind, mut qualifier) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
            // SAFETY: valid out pointers.
            let known = unsafe { CoGetApartmentType(&raw mut kind, &raw mut qualifier) }.is_ok();
            (known && qualifier == APTTYPEQUALIFIER_NONE).then_some(if kind == APTTYPE_MAINSTA {
                APTTYPE_STA
            } else {
                kind
            })
        }
        // A thread of its own: the test harness's may have COM already.
        std::thread::spawn(|| {
            assert_eq!(apartment(), None);
            {
                let _com = ComApartment::sta();
                assert_eq!(apartment(), Some(APTTYPE_STA));
                drop(ComApartment::sta());
                assert_eq!(apartment(), Some(APTTYPE_STA), "a nested one leaves the outer one");
            }
            assert_eq!(apartment(), None);

            // SAFETY: no preconditions; undone below.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().unwrap();
            drop(ComApartment::sta());
            assert_eq!(apartment(), Some(APTTYPE_MTA), "a thread with COM keeps it");
            // SAFETY: balances the CoInitializeEx above.
            unsafe { CoUninitialize() };
        })
        .join()
        .unwrap();
    }

    #[test]
    fn hwnd_conversion_keeps_low_32_bits() {
        let h = Hwnd::from_raw(0xFFFF_FFFF_0003_0596);
        assert_eq!(from_hwnd(to_hwnd(h)), Hwnd(0x3_0596));
    }
}
