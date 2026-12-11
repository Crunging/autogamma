//! Installing the service, elevation, and the tray's Start-with-Windows entry.
//!
//! `install` (elevated) copies the binaries to `%ProgramFiles%\autogamma`, registers the service as
//! auto-start `LocalSystem` with only the privileges it needs, restarts it on failure, and starts it.
//! `uninstall` (elevated) reverses that. Nothing else on the system is changed.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE};
use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, SC_HANDLE, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
    SERVICE_REQUIRED_PRIVILEGES_INFOW,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, Owned, PCWSTR, PWSTR, w};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::config::APP_DIR;
use crate::service::{DESCRIPTION, DISPLAY_NAME, SERVICE_NAME};
use crate::win::{is_elevated, known_folder, size_u32, wide};

/// The executables an installation consists of.
pub const BINARIES: &[&str] = &["autogamma.exe", "autogamma-cli.exe"];
/// Everything the service needs: no debug, impersonation, backup or TCB privileges, even as SYSTEM.
const REQUIRED_PRIVILEGES: &[&str] = &["SeChangeNotifyPrivilege", "SeCreateGlobalPrivilege"];
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

/// `%ProgramFiles%\autogamma`.
pub fn install_dir() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join(APP_DIR))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ServiceAvailability {
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
}

/// The service's state, queryable without elevation.
pub fn service_availability() -> windows_service::Result<ServiceAvailability> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
        Ok(service) => service,
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            return Ok(ServiceAvailability::NotInstalled);
        }
        Err(e) => return Err(e),
    };
    Ok(match service.query_status()?.current_state {
        ServiceState::Running => ServiceAvailability::Running,
        ServiceState::StartPending | ServiceState::ContinuePending => ServiceAvailability::Starting,
        ServiceState::StopPending | ServiceState::PausePending => ServiceAvailability::Stopping,
        ServiceState::Stopped | ServiceState::Paused => ServiceAvailability::Stopped,
    })
}

/// Binaries to put in the install directory, held in memory so that what was checked is what lands.
#[derive(Debug, Default)]
pub struct Payload {
    files: Vec<(&'static str, Vec<u8>)>,
}

impl Payload {
    /// The binaries in `dir` (`autogamma.exe` is required; the rest are optional).
    pub fn from_dir(dir: &Path) -> anyhow::Result<Self> {
        let mut payload = Self::default();
        for &name in BINARIES {
            let path = dir.join(name);
            match std::fs::read(&path) {
                Ok(bytes) => payload.add(name, bytes),
                Err(e) if e.kind() == io::ErrorKind::NotFound && name != "autogamma.exe" => {}
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            }
        }
        Ok(payload)
    }

    pub fn add(&mut self, name: &'static str, bytes: Vec<u8>) {
        debug_assert!(BINARIES.contains(&name));
        self.files.push((name, bytes));
    }

    pub fn files(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        self.files.iter().map(|(name, bytes)| (*name, bytes.as_slice()))
    }
}

/// Installs (or repairs) from the directory holding the running executable. Returns the installed
/// tray executable. Needs elevation.
pub fn install() -> anyhow::Result<PathBuf> {
    let source = std::env::current_exe()?.parent().context("executable has no directory")?.to_owned();
    let target = install_dir()?;
    // Repairing from the installed copy itself leaves the files alone.
    let payload = if same_dir(&source, &target) { None } else { Some(Payload::from_dir(&source)?) };
    deploy(payload.as_ref())
}

/// Stops the service, writes `payload` (if any) into the install directory, then (re)registers and
/// starts the service. Returns the installed tray executable. Needs elevation.
pub fn deploy(payload: Option<&Payload>) -> anyhow::Result<PathBuf> {
    if !is_elevated() {
        bail!("installing the service needs administrator rights");
    }
    let target = install_dir()?;
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let access = ServiceAccess::QUERY_STATUS
        | ServiceAccess::START
        | ServiceAccess::STOP
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::QUERY_CONFIG;

    let existing = manager.open_service(SERVICE_NAME, access).ok();
    if let Some(service) = &existing {
        stop_and_wait(service)?;
    }
    if let Some(payload) = payload
        && let Err(e) = write_payload(payload, &target)
    {
        // Never leave the service stopped. Each file is either fully replaced or back as it was, so
        // whatever is installed now runs.
        if let Some(service) = &existing
            && let Err(start) = start_and_wait(service)
        {
            tracing::error!("restarting the service after a failed install: {start:#}");
        }
        return Err(e);
    }

    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: target.join("autogamma.exe"),
        launch_arguments: vec![OsString::from("service")],
        dependencies: Vec::new(),
        account_name: None, // LocalSystem
        account_password: None,
    };
    let service = match existing {
        Some(service) => {
            service.change_config(&info)?;
            service
        }
        None => manager.create_service(&info, access)?,
    };
    service.set_description(DESCRIPTION)?;
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_hours(24)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(2) },
            ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(10) },
            ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(60) },
        ]),
    })?;
    service.set_failure_actions_on_non_crash_failures(true)?;
    restrict_privileges(&service)?;

    start_and_wait(&service)?;
    tracing::info!(dir = %target.display(), "installed and started the service");
    Ok(target.join("autogamma.exe"))
}

/// Stops and removes the service and the installed files. Needs elevation.
pub fn uninstall() -> anyhow::Result<()> {
    if !is_elevated() {
        bail!("removing the service needs administrator rights");
    }
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    match manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)
    {
        Ok(service) => {
            stop_and_wait(&service)?;
            service.delete()?;
            tracing::info!("service removed");
        }
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let dir = install_dir()?;
    for name in BINARIES {
        remove_file(&dir.join(name));
    }
    let _ = std::fs::remove_dir(&dir); // only if empty; a running tray is cleaned up at reboot
    Ok(())
}

fn stop_and_wait(service: &windows_service::service::Service) -> anyhow::Result<()> {
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        wait_for(service, ServiceState::Stopped, Duration::from_secs(20))?;
    }
    Ok(())
}

fn wait_for(
    service: &windows_service::service::Service,
    state: ServiceState,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = service.query_status()?;
        if status.current_state == state {
            return Ok(());
        }
        if state == ServiceState::Running && status.current_state == ServiceState::Stopped {
            bail!("the service stopped during startup ({:?})", status.exit_code);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for the service to reach {state:?} (it is {:?})", status.current_state);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn restrict_privileges(service: &windows_service::service::Service) -> anyhow::Result<()> {
    // REG_MULTI_SZ: NUL-separated, double-NUL-terminated.
    let mut multi: Vec<u16> = REQUIRED_PRIVILEGES
        .iter()
        .flat_map(|p| std::ffi::OsStr::new(p).encode_wide().chain(std::iter::once(0)))
        .collect();
    multi.push(0);
    let info = SERVICE_REQUIRED_PRIVILEGES_INFOW { pmszRequiredPrivileges: PWSTR(multi.as_mut_ptr()) };
    // SAFETY: the handle is a live service handle with SERVICE_CHANGE_CONFIG; `info` and the string it
    // points to outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            SC_HANDLE(service.raw_handle()),
            SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
            Some((&raw const info).cast()),
        )
    }
    .context("restricting the service's privileges")
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Writes `bytes` over `to`. The new file is written beside it first, so a failure never leaves a
/// half-written executable. A running executable cannot be overwritten but can be renamed, so a locked
/// target is moved aside and deleted at the next reboot.
fn write_payload(payload: &Payload, target: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(target).with_context(|| format!("creating {}", target.display()))?;
    for (name, bytes) in &payload.files {
        replace_file(bytes, &target.join(name))?;
    }
    Ok(())
}

fn start_and_wait(service: &windows_service::service::Service) -> anyhow::Result<()> {
    service.start::<&str>(&[])?;
    wait_for(service, ServiceState::Running, Duration::from_secs(20))
        .context("the service did not start; see %ProgramData%\\autogamma\\logs")
}

/// Writes `bytes` to `to` without ever leaving `to` missing.
fn replace_file(bytes: &[u8], to: &Path) -> anyhow::Result<()> {
    replace_file_with(bytes, to, rename_patiently)
}

/// [`replace_file`], with the final move into place supplied (tests make it fail). The current file is
/// moved aside rather than deleted (a running executable can be renamed but not deleted), so a failed
/// move can put it back.
fn replace_file_with(
    bytes: &[u8],
    to: &Path,
    move_into_place: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<()> {
    let mut staged = to.as_os_str().to_owned();
    staged.push(".new");
    let staged = PathBuf::from(staged);
    std::fs::write(&staged, bytes).with_context(|| format!("writing {}", staged.display()))?;
    let aside = to.exists().then(|| to.with_extension(format!("old-{}", std::process::id())));
    if let Some(aside) = &aside
        && let Err(e) = std::fs::rename(to, aside)
    {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("moving {} aside", to.display()));
    }
    if let Err(e) = move_into_place(&staged, to) {
        if let Some(aside) = &aside
            && let Err(back) = std::fs::rename(aside, to)
        {
            tracing::error!("putting {} back: {back}", to.display());
        }
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("moving {} into place", staged.display()));
    }
    if let Some(aside) = &aside {
        remove_file(aside); // now, or at reboot if it is still running
    }
    Ok(())
}

/// Renames, retrying for about two seconds: antivirus often holds a freshly written executable open
/// while it scans it.
fn rename_patiently(from: &Path, to: &Path) -> io::Result<()> {
    let mut retries = 10;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if retries > 0 => {
                tracing::debug!("moving {} into place: {e}; retrying", from.display());
                retries -= 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

fn remove_file(path: &Path) {
    if path.exists() && std::fs::remove_file(path).is_err() {
        delete_at_reboot(path);
    }
}

fn delete_at_reboot(path: &Path) {
    let path_w = HSTRING::from(path.as_os_str());
    // SAFETY: valid path string; a null destination with DELAY_UNTIL_REBOOT schedules deletion.
    let scheduled = unsafe { MoveFileExW(&path_w, PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
    if let Err(e) = scheduled {
        tracing::warn!("could not schedule {} for deletion: {e}", path.display());
    }
}

fn helper_error_file() -> io::Result<PathBuf> {
    Ok(crate::config::service_log_dir()?.join("last-setup-error.txt"))
}

/// Called by the elevated helper: leaves the failure (or clears a stale one) where the unelevated tray
/// can read it, since a UAC-launched process has no channel back except its exit code.
pub fn record_helper_result(result: &anyhow::Result<()>) {
    let Ok(path) = helper_error_file() else { return };
    match result {
        Ok(()) => {
            let _ = std::fs::remove_file(path);
        }
        Err(e) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, format!("{e:#}"));
        }
    }
}

/// The last failure [`record_helper_result`] left behind.
#[must_use]
pub fn last_helper_error() -> Option<String> {
    std::fs::read_to_string(helper_error_file().ok()?).ok().filter(|s| !s.trim().is_empty())
}

/// Runs this executable elevated (UAC prompt) with `arguments` and waits for it. Returns its exit
/// code, or `Ok(None)` if the user declined the prompt. Blocks: call it off the UI thread.
pub fn run_elevated(arguments: &str) -> anyhow::Result<Option<u32>> {
    let exe = wide(std::env::current_exe()?);
    let arguments = wide(arguments);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_u32::<SHELLEXECUTEINFOW>(),
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` is initialized with cbSize, and its strings outlive the call.
    if let Err(e) = unsafe { ShellExecuteExW(&raw mut info) } {
        if e.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(None);
        }
        return Err(e).context("starting the elevated helper");
    }
    if info.hProcess.is_invalid() {
        bail!("the elevated helper did not start");
    }
    // SAFETY: SEE_MASK_NOCLOSEPROCESS hands us the process handle to close.
    let process: Owned<HANDLE> = unsafe { Owned::new(info.hProcess) };
    // SAFETY: valid process handle.
    unsafe { WaitForSingleObject(*process, INFINITE) };
    let mut code = 0u32;
    // SAFETY: valid process handle and out pointer.
    unsafe { GetExitCodeProcess(*process, &raw mut code) }?;
    Ok(Some(code))
}

/// The tray's entry under `HKCU\...\Run`.
pub mod autostart {
    use super::{
        ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HKEY_CURRENT_USER, HSTRING, REG_SZ, RRF_RT_REG_SZ,
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, w,
    };
    use std::path::Path;

    const RUN_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const VALUE: windows::core::PCWSTR = w!("autogamma");

    #[must_use]
    pub fn is_enabled() -> bool {
        // SAFETY: valid key and value names; a size-only query.
        let status =
            unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, RRF_RT_REG_SZ, None, None, None) };
        status == ERROR_SUCCESS
    }

    /// Starts `exe` at sign-in.
    pub fn enable(exe: &Path) -> windows::core::Result<()> {
        let command = HSTRING::from(format!("\"{}\"", exe.display()));
        let bytes = u32::try_from((command.len() + 1) * 2).unwrap_or(u32::MAX);
        // SAFETY: REG_SZ data is the NUL-terminated wide string, `bytes` long including the NUL.
        unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, REG_SZ.0, Some(command.as_ptr().cast()), bytes)
        }
        .ok()
    }

    pub fn disable() -> windows::core::Result<()> {
        // SAFETY: valid key and value names.
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE) };
        if status == ERROR_FILE_NOT_FOUND { Ok(()) } else { status.ok() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary folder, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("autogamma-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn replacing_a_file_swaps_it_and_leaves_nothing_behind() {
        let dir = Scratch::new("replace-swap");
        let to = dir.0.join("tool.exe");
        std::fs::write(&to, b"old").unwrap();
        replace_file(b"new", &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert_eq!(dir.names(), ["tool.exe"]);
    }

    #[test]
    fn a_missing_file_is_created() {
        let dir = Scratch::new("replace-create");
        let to = dir.0.join("tool.exe");
        replace_file(b"new", &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert_eq!(dir.names(), ["tool.exe"]);
    }

    #[test]
    fn a_failed_swap_puts_the_old_file_back() {
        let dir = Scratch::new("replace-fail");
        let to = dir.0.join("tool.exe");
        std::fs::write(&to, b"old").unwrap();
        let error =
            replace_file_with(b"new", &to, |_, _| Err(io::Error::other("held by a scanner"))).unwrap_err();
        assert!(format!("{error:#}").contains("held by a scanner"), "{error:#}");
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        assert_eq!(dir.names(), ["tool.exe"]);
    }
}
