//! The tray menu in the Windows app theme: dark when apps are set to dark, light otherwise.
//!
//! Win32 popup menus are drawn light unless the process opts in to the app theme, and uxtheme offers
//! that opt-in only through exports with no name, just an ordinal. They have had these ordinals and
//! signatures since Windows 10 1903. On an older build, or if uxtheme or one of the exports is missing,
//! nothing is called and menus stay light.

use std::sync::OnceLock;

use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::core::{PCSTR, PCWSTR, w};

use crate::win::size_u32;

/// Windows 10 1903, the first build whose uxtheme has all three exports at these ordinals.
const FIRST_BUILD: u32 = 18362;

/// `PreferredAppMode::AllowDark`: menus follow the app theme the user chose.
const ALLOW_DARK: i32 = 1;

/// What the `lParam` of the `WM_SETTINGCHANGE` Windows broadcasts when the app theme changes names.
const THEME_AREA: &str = "ImmersiveColorSet";

static UXTHEME: OnceLock<Option<Uxtheme>> = OnceLock::new();

/// How `GetProcAddress` returns an export, whatever its signature.
type Export = unsafe extern "system" fn() -> isize;

/// The uxtheme exports that decide the theme popup menus are drawn in.
struct Uxtheme {
    /// Ordinal 135: `PreferredAppMode SetPreferredAppMode(PreferredAppMode)`.
    set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32,
    /// Ordinal 136: `void FlushMenuThemes()`, which drops the theme data menus were drawn with.
    flush_menu_themes: unsafe extern "system" fn(),
    /// Ordinal 104: `void RefreshImmersiveColorPolicyState()`, which rereads the app theme.
    refresh_immersive_color_policy_state: unsafe extern "system" fn(),
}

impl Uxtheme {
    /// The exports of System32's uxtheme, which then stays loaded for the life of the process.
    fn load() -> Option<Self> {
        if windows_build() < FIRST_BUILD {
            return None;
        }
        // SAFETY: a valid DLL name; the flag confines the search to System32, whatever the default.
        let module = unsafe { LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
        let export = |ordinal: usize| {
            // SAFETY: `module` is loaded; a name whose high-order bits are all zero is an ordinal.
            unsafe { GetProcAddress(module, PCSTR(std::ptr::without_provenance(ordinal))) }
        };
        let (set_preferred_app_mode, flush_menu_themes, refresh_immersive_color_policy_state) =
            (export(135)?, export(136)?, export(104)?);
        Some(Self {
            // SAFETY: from FIRST_BUILD on, ordinal 135 is SetPreferredAppMode, with this signature.
            set_preferred_app_mode: unsafe {
                std::mem::transmute::<Export, unsafe extern "system" fn(i32) -> i32>(set_preferred_app_mode)
            },
            // SAFETY: from FIRST_BUILD on, ordinal 136 is FlushMenuThemes, with this signature.
            flush_menu_themes: unsafe {
                std::mem::transmute::<Export, unsafe extern "system" fn()>(flush_menu_themes)
            },
            // SAFETY: from FIRST_BUILD on, ordinal 104 is RefreshImmersiveColorPolicyState, with this
            // signature.
            refresh_immersive_color_policy_state: unsafe {
                std::mem::transmute::<Export, unsafe extern "system" fn()>(
                    refresh_immersive_color_policy_state,
                )
            },
        })
    }
}

/// Lets popup menus follow the app theme from now on. Call before the first menu.
pub(super) fn follow_app_theme() {
    if let Some(uxtheme) = UXTHEME.get_or_init(Uxtheme::load) {
        // SAFETY: takes and returns a plain enum value.
        unsafe { (uxtheme.set_preferred_app_mode)(ALLOW_DARK) };
        // SAFETY: no arguments or preconditions.
        unsafe { (uxtheme.flush_menu_themes)() };
    }
}

/// Lets the next menu pick up a new app theme, if this `WM_SETTINGCHANGE` announces one. For the window
/// procedure itself, while `lparam` is valid: the app may handle the message after it has returned.
pub(super) fn on_setting_change(lparam: LPARAM) {
    if let Some(Some(uxtheme)) = UXTHEME.get()
        && names_theme_area(lparam)
    {
        // SAFETY: no arguments or preconditions.
        unsafe { (uxtheme.refresh_immersive_color_policy_state)() };
        // SAFETY: as above.
        unsafe { (uxtheme.flush_menu_themes)() };
    }
}

/// Whether a `WM_SETTINGCHANGE` `lParam` names the app theme's area.
fn names_theme_area(lparam: LPARAM) -> bool {
    let area = PCWSTR(std::ptr::with_exposed_provenance(lparam.0.cast_unsigned()));
    // SAFETY: the lParam of WM_SETTINGCHANGE is null or a NUL-terminated string, valid while the message
    // is handled.
    !area.is_null() && unsafe { area.to_string() }.is_ok_and(|area| area.eq_ignore_ascii_case(THEME_AREA))
}

/// The Windows build number, as `RtlGetVersion` reports it whatever the process's manifest declares
/// support for (`GetVersionExW` does not).
fn windows_build() -> u32 {
    let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: size_u32::<OSVERSIONINFOW>(), ..Default::default() };
    // SAFETY: `info` is an OSVERSIONINFOW with its size set, as the call requires.
    let status = unsafe { RtlGetVersion(&raw mut info) };
    if status.is_ok() { info.dwBuildNumber } else { 0 }
}

#[cfg(test)]
mod tests {
    use windows::core::HSTRING;

    use super::*;

    #[test]
    fn finds_the_exports_on_supported_windows() {
        assert!(windows_build() >= FIRST_BUILD, "build {}", windows_build());
        assert!(Uxtheme::load().is_some());
    }

    #[test]
    fn only_the_app_theme_area_is_a_theme_change() {
        let lparam = |area: &HSTRING| LPARAM(area.as_ptr().expose_provenance().cast_signed());
        assert!(names_theme_area(lparam(&HSTRING::from("ImmersiveColorSet"))));
        assert!(!names_theme_area(lparam(&HSTRING::from("Policy"))));
        assert!(!names_theme_area(LPARAM(0)));
    }
}
