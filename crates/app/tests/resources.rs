//! Both executables carry what Windows shows them by and starts them with: the application icon, the
//! version information and the application manifest (`build.rs`). Each is read back from the built files
//! through the APIs the shell and the loader use, so anything Windows would not accept fails here.

use std::ffi::c_void;
use std::mem::offset_of;

use autogamma::win::size_u32;
use windows::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VFT_APP, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    ACTCTX_COMPATIBILITY_ELEMENT_TYPE_OS, ACTCTX_RUN_LEVEL_AS_INVOKER, ACTCTXW,
    ACTIVATION_CONTEXT_ASSEMBLY_DETAILED_INFORMATION, ACTIVATION_CONTEXT_COMPATIBILITY_INFORMATION,
    ACTIVATION_CONTEXT_DETAILED_INFORMATION, ACTIVATION_CONTEXT_RUN_LEVEL_INFORMATION,
    COMPATIBILITY_CONTEXT_ELEMENT, CreateActCtxW, QueryActCtxSettingsW, QueryActCtxW, ReleaseActCtx,
};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW, LoadResource,
    LockResource, SizeofResource,
};
use windows::Win32::System::SystemServices::{
    ACTIVATION_CONTEXT_INFO_CLASS, ActivationContextDetailedInformation,
    AssemblyDetailedInformationInActivationContext, CompatibilityInformationInActivationContext,
    RunlevelInformationInActivationContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, LR_DEFAULTCOLOR, RT_GROUP_ICON, RT_ICON,
};
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR, w};

/// Each executable with the file name it was built as.
const EXECUTABLES: [(&str, &str); 2] = [
    (env!("CARGO_BIN_EXE_autogamma"), "autogamma.exe"),
    (env!("CARGO_BIN_EXE_autogamma-cli"), "autogamma-cli.exe"),
];

/// The `supportedOS` ID of Windows 10 and 11.
const WINDOWS_10: GUID = GUID::from_u128(0x8e0f_7a12_bfb3_4fe8_b9a5_48fd_50a1_5a9a);

/// `ACTCTX_FLAG_RESOURCE_NAME_VALID`.
const RESOURCE_NAME_VALID: u32 = 0x8;

/// `CREATEPROCESS_MANIFEST_RESOURCE_ID`, the manifest the loader applies to an executable.
const PROCESS_MANIFEST: u16 = 1;

/// The icon format version `CreateIconFromResourceEx` takes, the only one there is.
const ICON_FORMAT: u32 = 0x0003_0000;

#[test]
fn both_executables_have_the_application_icon_at_every_size() {
    for (exe, _) in EXECUTABLES {
        let resources = Resources::open(exe);
        // The shell shows an executable's first icon group.
        let group = resources.get(RT_GROUP_ICON, 1).unwrap_or_else(|| panic!("{exe}: no icon group"));
        let count = usize::from(u16::from_le_bytes([group[4], group[5]]));
        let (entries, rest) = group[6..].as_chunks::<14>();
        assert_eq!((entries.len(), rest.len()), (count, 0), "{exe}");
        let mut sizes = Vec::new();
        for entry in entries {
            let size = if entry[0] == 0 { 256 } else { i32::from(entry[0]) };
            let bits = u16::from_le_bytes([entry[6], entry[7]]);
            let length = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
            let id = u16::from_le_bytes([entry[12], entry[13]]);
            assert_eq!(bits, 32, "{exe}: {size} px");
            let image = resources.get(RT_ICON, id).unwrap_or_else(|| panic!("{exe}: no {size} px image"));
            assert_eq!(image.len(), length as usize, "{exe}: {size} px");
            // SAFETY: `image` is a whole icon image; the call only reads it.
            let icon =
                unsafe { CreateIconFromResourceEx(image, true, ICON_FORMAT, size, size, LR_DEFAULTCOLOR) }
                    .unwrap_or_else(|e| panic!("{exe}: {size} px image: {e}"));
            // SAFETY: the icon we just made.
            unsafe { DestroyIcon(icon) }.unwrap();
            sizes.push(size);
        }
        assert_eq!(sizes, [16, 20, 24, 32, 40, 48, 64, 96, 256], "{exe}");
    }
}

/// What a newer download reads from the installed copy to tell whether it replaces it.
#[test]
fn the_version_is_read_back_from_an_executable_and_missing_from_a_file_without_one() {
    let version = env!("CARGO_PKG_VERSION").parse().unwrap();
    for (exe, _) in EXECUTABLES {
        assert_eq!(autogamma::win::file_version(exe.as_ref()).unwrap(), Some(version), "{exe}");
    }
    // Releases up to 0.2.2 had no resources at all. Neither has a file that is no executable.
    let plain = std::env::temp_dir().join(format!("autogamma-no-version-{}.exe", std::process::id()));
    std::fs::write(&plain, b"no resources here").unwrap();
    let read = autogamma::win::file_version(&plain);
    std::fs::remove_file(&plain).unwrap();
    assert_eq!(read.unwrap(), None);
    // A file that is not there is an error, not a copy without a version.
    assert!(autogamma::win::file_version(&plain).is_err());
}

/// What decides whether a download replaces the installed copy, and whether an install would go back
/// a version.
#[test]
fn the_installed_copy_is_compared_only_when_it_is_another_file_than_the_one_run() {
    let (built, _) = EXECUTABLES[0];
    let version = env!("CARGO_PKG_VERSION").parse().unwrap();
    let target = std::env::temp_dir().join(format!("autogamma-installed-{}", std::process::id()));
    std::fs::create_dir_all(&target).unwrap();
    let installed = target.join("autogamma.exe");
    let other_installed = |exe: &str| autogamma::install::other_installed(exe.as_ref(), &target);

    let nothing_installed = other_installed(built);
    // A release up to 0.2.2: no version, so older than any build that asks.
    std::fs::write(&installed, b"no resources here").unwrap();
    let unstamped = other_installed(built);
    std::fs::copy(built, &installed).unwrap();
    let stamped = other_installed(built);
    // The installed copy never replaces itself, whatever its version.
    let itself = other_installed(installed.to_str().unwrap());
    std::fs::remove_dir_all(&target).unwrap();

    assert_eq!(nothing_installed.unwrap(), None);
    assert_eq!(unstamped.unwrap(), Some("0.0.0".parse().unwrap()));
    assert_eq!(stamped.unwrap(), Some(version));
    assert_eq!(itself.unwrap(), None);
}

#[test]
fn both_executables_have_version_information_with_the_crate_version() {
    let part = |s: &str| s.parse::<u32>().unwrap();
    let high = part(env!("CARGO_PKG_VERSION_MAJOR")) << 16 | part(env!("CARGO_PKG_VERSION_MINOR"));
    let low = part(env!("CARGO_PKG_VERSION_PATCH")) << 16;
    for (exe, file_name) in EXECUTABLES {
        let info = VersionInfo::read(exe);
        let fixed = info.fixed();
        assert_eq!(fixed.dwSignature, 0xFEEF_04BD, "{exe}");
        assert_eq!((fixed.dwFileVersionMS, fixed.dwFileVersionLS), (high, low), "{exe}");
        assert_eq!((fixed.dwProductVersionMS, fixed.dwProductVersionLS), (high, low), "{exe}");
        assert_eq!(fixed.dwFileType, VFT_APP.0.cast_unsigned(), "{exe}");
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(info.string("ProductName").as_deref(), Some("autogamma"), "{exe}");
        // What Task Manager shows as the process name.
        assert_eq!(info.string("FileDescription").as_deref(), Some("autogamma"), "{exe}");
        assert_eq!(info.string("FileVersion").as_deref(), Some(version), "{exe}");
        assert_eq!(info.string("ProductVersion").as_deref(), Some(version), "{exe}");
        assert_eq!(info.string("OriginalFilename").as_deref(), Some(file_name), "{exe}");
        // Nobody's name: no company and no copyright holder.
        assert_eq!(info.string("CompanyName"), None, "{exe}");
        assert_eq!(info.string("LegalCopyright"), None, "{exe}");
    }
}

#[test]
fn both_executables_run_as_invoker_per_monitor_dpi_aware_with_common_controls_6() {
    for (exe, _) in EXECUTABLES {
        let context = ActivationContext::of(exe);
        let run_level: ACTIVATION_CONTEXT_RUN_LEVEL_INFORMATION =
            context.query_fixed(RunlevelInformationInActivationContext);
        assert_eq!(run_level.RunLevel, ACTCTX_RUN_LEVEL_AS_INVOKER, "{exe}");
        assert_eq!(run_level.UiAccess, 0, "{exe}");
        assert_eq!(
            context.setting(w!("http://schemas.microsoft.com/SMI/2016/WindowsSettings"), w!("dpiAwareness")),
            "PerMonitorV2",
            "{exe}"
        );
        assert_eq!(context.supported_os(), [WINDOWS_10], "{exe}");
        let assemblies = context.assemblies();
        assert!(
            assemblies.iter().any(|identity| identity.starts_with("Microsoft.Windows.Common-Controls,")
                && identity.contains("version=\"6.")),
            "{exe}: {assemblies:?}"
        );
    }
}

/// An executable's resources, mapped as data: none of its code runs.
struct Resources(HMODULE);

impl Resources {
    fn open(exe: &str) -> Self {
        let flags = LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE;
        // SAFETY: a valid path; mapped as a data file, nothing in it runs.
        Self(unsafe { LoadLibraryExW(&HSTRING::from(exe), None, flags) }.unwrap())
    }

    /// Resource `id` of type `kind`, as the shell finds it.
    fn get(&self, kind: PCWSTR, id: u16) -> Option<&[u8]> {
        let name = PCWSTR(std::ptr::without_provenance(usize::from(id)));
        // SAFETY: the module is mapped; an integer name and type are valid resource names.
        let info = unsafe { FindResourceW(Some(self.0), name, kind) };
        if info.is_invalid() {
            return None;
        }
        // SAFETY: `info` is a resource of this module.
        let size = unsafe { SizeofResource(Some(self.0), info) };
        // SAFETY: as above.
        let data = unsafe { LoadResource(Some(self.0), info) }.ok()?;
        // SAFETY: `data` is a loaded resource of this module.
        let bytes = unsafe { LockResource(data) };
        // SAFETY: the resource is `size` bytes, mapped for as long as the module is.
        Some(unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), size as usize) })
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        // SAFETY: the module we mapped.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

/// An executable's version information, as Explorer's Details tab reads it.
struct VersionInfo(Vec<u8>);

impl VersionInfo {
    fn read(exe: &str) -> Self {
        let path = HSTRING::from(exe);
        // SAFETY: a valid path.
        let size = unsafe { GetFileVersionInfoSizeW(&path, None) };
        assert!(size > 0, "{exe}: no version information");
        let mut data = vec![0u8; size as usize];
        // SAFETY: `data` holds the `size` bytes the call writes.
        unsafe { GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()) }.unwrap();
        Self(data)
    }

    /// The value at `path` and its length (in bytes, or in characters for a string).
    fn query(&self, path: &str) -> Option<(*const c_void, usize)> {
        let mut value: *mut c_void = std::ptr::null_mut();
        let mut length = 0u32;
        // SAFETY: `self.0` is version information from GetFileVersionInfoW; both outputs are writable.
        let found = unsafe {
            VerQueryValueW(self.0.as_ptr().cast(), &HSTRING::from(path), &raw mut value, &raw mut length)
        };
        (found.as_bool() && !value.is_null()).then_some((value.cast_const(), length as usize))
    }

    fn fixed(&self) -> VS_FIXEDFILEINFO {
        let (value, length) = self.query("\\").expect("a VS_FIXEDFILEINFO");
        assert_eq!(length, size_of::<VS_FIXEDFILEINFO>());
        // SAFETY: VerQueryValueW points at a whole VS_FIXEDFILEINFO inside `self.0`.
        unsafe { value.cast::<VS_FIXEDFILEINFO>().read_unaligned() }
    }

    /// A string of the first language listed, the one Explorer shows.
    fn string(&self, key: &str) -> Option<String> {
        let (value, length) = self.query("\\VarFileInfo\\Translation").expect("a translation");
        assert!(length >= 4);
        // SAFETY: a translation is a language and a code page, two 16-bit values inside `self.0`.
        let [language, code_page] = unsafe { value.cast::<[u16; 2]>().read_unaligned() };
        let (value, length) =
            self.query(&format!("\\StringFileInfo\\{language:04x}{code_page:04x}\\{key}"))?;
        // SAFETY: VerQueryValueW points at `length` UTF-16 units inside `self.0`.
        let units = unsafe { std::slice::from_raw_parts(value.cast::<u16>(), length) };
        Some(String::from_utf16_lossy(units).trim_end_matches('\0').to_owned())
    }
}

/// The activation context the loader makes from an executable's manifest when it starts it.
struct ActivationContext(HANDLE);

impl ActivationContext {
    fn of(exe: &str) -> Self {
        let path = HSTRING::from(exe);
        let request = ACTCTXW {
            cbSize: size_u32::<ACTCTXW>(),
            dwFlags: RESOURCE_NAME_VALID,
            lpSource: PCWSTR(path.as_ptr()),
            lpResourceName: PCWSTR(std::ptr::without_provenance(usize::from(PROCESS_MANIFEST))),
            ..Default::default()
        };
        // SAFETY: `request` is initialized and `path` outlives the call.
        Self(unsafe { CreateActCtxW(&raw const request) }.unwrap_or_else(|e| panic!("{exe}: {e}")))
    }

    /// One kind of information about the context, with the assembly `index` for per-assembly kinds, in
    /// a buffer aligned for any of the structures it holds.
    fn query(&self, class: ACTIVATION_CONTEXT_INFO_CLASS, index: Option<u32>) -> Vec<u64> {
        let class = class.0.cast_unsigned();
        let index = index.as_ref().map(|index| std::ptr::from_ref(index).cast::<c_void>());
        let mut needed = 0;
        // SAFETY: without a buffer the call only reports the size it needs.
        let _ = unsafe { QueryActCtxW(0, self.0, index, class, None, 0, Some(&raw mut needed)) };
        let mut buffer = vec![0u64; needed.div_ceil(8)];
        // SAFETY: `buffer` holds `needed` bytes.
        unsafe { QueryActCtxW(0, self.0, index, class, Some(buffer.as_mut_ptr().cast()), needed, None) }
            .unwrap();
        buffer
    }

    fn query_fixed<T: Copy>(&self, class: ACTIVATION_CONTEXT_INFO_CLASS) -> T {
        let buffer = self.query(class, None);
        assert!(buffer.len() * 8 >= size_of::<T>());
        // SAFETY: the buffer is aligned and large enough for the structure the class returns.
        unsafe { buffer.as_ptr().cast::<T>().read() }
    }

    fn setting(&self, namespace: PCWSTR, name: PCWSTR) -> String {
        let mut value = [0u16; 64];
        let mut written = 0;
        // SAFETY: `value` holds `value.len()` units.
        unsafe {
            QueryActCtxSettingsW(
                None,
                Some(self.0),
                namespace,
                name,
                Some(PWSTR(value.as_mut_ptr())),
                value.len(),
                Some(&raw mut written),
            )
        }
        .unwrap();
        String::from_utf16_lossy(&value[..written]).trim_end_matches('\0').to_owned()
    }

    /// The Windows versions the manifest declares support for.
    fn supported_os(&self) -> Vec<GUID> {
        let buffer = self.query(CompatibilityInformationInActivationContext, None);
        let info = buffer.as_ptr().cast::<ACTIVATION_CONTEXT_COMPATIBILITY_INFORMATION>();
        // SAFETY: the buffer starts with the element count.
        let count = unsafe { (*info).ElementCount } as usize;
        let start = offset_of!(ACTIVATION_CONTEXT_COMPATIBILITY_INFORMATION, Elements);
        assert!(buffer.len() * 8 >= start + count * size_of::<COMPATIBILITY_CONTEXT_ELEMENT>());
        // SAFETY: the elements start inside the buffer (checked above).
        let first = unsafe { &raw const (*info).Elements }.cast::<COMPATIBILITY_CONTEXT_ELEMENT>();
        // SAFETY: `count` aligned elements, all inside the buffer (checked above).
        let elements = unsafe { std::slice::from_raw_parts(first, count) };
        elements.iter().filter(|e| e.Type == ACTCTX_COMPATIBILITY_ELEMENT_TYPE_OS).map(|e| e.Id).collect()
    }

    /// The encoded identity of each assembly in the context: the executable's own, then what its manifest
    /// depends on.
    fn assemblies(&self) -> Vec<String> {
        let context: ACTIVATION_CONTEXT_DETAILED_INFORMATION =
            self.query_fixed(ActivationContextDetailedInformation);
        (1..=context.ulAssemblyCount)
            .map(|index| {
                let buffer = self.query(AssemblyDetailedInformationInActivationContext, Some(index));
                assert!(buffer.len() * 8 >= size_of::<ACTIVATION_CONTEXT_ASSEMBLY_DETAILED_INFORMATION>());
                // SAFETY: the buffer is aligned and holds the structure, followed by its strings.
                let assembly = unsafe {
                    buffer.as_ptr().cast::<ACTIVATION_CONTEXT_ASSEMBLY_DETAILED_INFORMATION>().read()
                };
                let identity = assembly.lpAssemblyEncodedAssemblyIdentity;
                if identity.is_null() {
                    return String::new();
                }
                // SAFETY: a NUL-terminated string inside `buffer`, which is still alive.
                unsafe { identity.to_string() }.unwrap()
            })
            .collect()
    }
}

impl Drop for ActivationContext {
    fn drop(&mut self) {
        // SAFETY: the context we created.
        unsafe { ReleaseActCtx(self.0) };
    }
}
