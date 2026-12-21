//! autogamma's shortcut in the Start menu, for every user: where it is found, and started again after
//! Exit, as any installed app is.

use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    IPersistFile,
};
use windows::Win32::UI::Shell::{FOLDERID_CommonPrograms, IShellLinkW, ShellLink};
use windows::core::{HSTRING, Interface as _};

use crate::win::known_folder;

/// `%ProgramData%\Microsoft\Windows\Start Menu\Programs\autogamma.lnk`.
pub(super) fn path() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_CommonPrograms)?.join("autogamma.lnk"))
}

/// Makes `link` a shortcut that starts `exe`, replacing whatever is there.
pub(super) fn create(link: &Path, exe: &Path) -> windows::core::Result<()> {
    let _com = Com::init()?;
    let shortcut = shell_link()?;
    // SAFETY: a valid string, for the length of the call.
    unsafe { shortcut.SetPath(&HSTRING::from(exe.as_os_str())) }?;
    if let Some(dir) = exe.parent() {
        // SAFETY: as above.
        unsafe { shortcut.SetWorkingDirectory(&HSTRING::from(dir.as_os_str())) }?;
    }
    // SAFETY: as above.
    unsafe { shortcut.SetDescription(&HSTRING::from(env!("CARGO_PKG_DESCRIPTION"))) }?;
    // SAFETY: as above; the file is written once, and the object is not used after.
    unsafe { shortcut.cast::<IPersistFile>()?.Save(&HSTRING::from(link.as_os_str()), true) }
}

/// Removes the shortcut at `link`. Having none is no error.
pub(super) fn remove(link: &Path) -> io::Result<()> {
    match std::fs::remove_file(link) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// A new, empty shell link object. COM must be initialized on this thread.
fn shell_link() -> windows::core::Result<IShellLinkW> {
    // SAFETY: the shell's own in-process class, created on a thread with COM initialized.
    unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
}

/// COM, initialized on this thread until dropped.
struct Com;

impl Com {
    fn init() -> windows::core::Result<Self> {
        // SAFETY: no preconditions. Success (S_FALSE included, already initialized) is balanced by the
        // drop below.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx in `init`, on the same thread.
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Com::STGM_READ;

    use super::*;
    use crate::scratch::Scratch;

    /// What the shortcut at `link` starts, read back the way the shell reads it.
    fn target(link: &Path) -> PathBuf {
        let _com = Com::init().unwrap();
        let shortcut = shell_link().unwrap();
        // SAFETY: a valid path, for the length of the call.
        unsafe { shortcut.cast::<IPersistFile>().unwrap().Load(&HSTRING::from(link.as_os_str()), STGM_READ) }
            .unwrap();
        let mut path = [0u16; 260];
        // SAFETY: `path` is a writable buffer of the length passed; no find data is asked for.
        unsafe { shortcut.GetPath(&mut path, std::ptr::null_mut(), 0) }.unwrap();
        PathBuf::from(crate::win::from_wide(&path))
    }

    #[test]
    fn the_shortcut_starts_the_installed_copy_and_goes_with_it() {
        let menu = Scratch::new("start-menu");
        let link = menu.0.join("autogamma.lnk");
        // Any existing executable stands in for the installed copy.
        let installed = std::env::current_exe().unwrap();
        create(&link, &installed).unwrap();
        assert_eq!(target(&link), installed);

        // A repair or an update makes it again over one that no longer leads there.
        let elsewhere = menu.0.join("elsewhere.exe");
        std::fs::copy(&installed, &elsewhere).unwrap();
        create(&link, &elsewhere).unwrap();
        create(&link, &installed).unwrap();
        assert_eq!(target(&link), installed);

        remove(&link).unwrap();
        assert!(!link.exists());
        remove(&link).expect("already gone is no error");
    }
}
