//! Installing the service, elevation, the tray's Start-with-Windows entry, and the entry in Settings >
//! Apps > Installed apps.
//!
//! `install` (elevated) copies the binaries to `%ProgramFiles%\autogamma`, registers the service as
//! auto-start `LocalSystem` with only the privileges it needs, restarts it on failure, and starts it.
//! The service, once running, lists the installation in Installed apps ([`list_in_installed_apps`]).
//! `uninstall` (elevated) reverses all of that. Nothing else on the system is changed.

mod installed_apps;

use std::ffi::OsString;
use std::io::{self, Read as _};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use autogamma_release::Version;
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE};
use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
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
use crate::win::{ComApartment, file_version, is_elevated, known_folder, size_u32, wide};

/// The executables an installation consists of: the files a release ships.
pub const BINARIES: &[&str] = autogamma_release::FILES;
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

/// Whether this process runs from the installed copy.
#[must_use]
pub fn running_installed() -> bool {
    let installed = install_dir().map(|dir| dir.join("autogamma.exe"));
    match (std::env::current_exe(), installed) {
        (Ok(current), Ok(installed)) => same_path(&current, &installed),
        _ => false,
    }
}

/// Whether this copy is there to replace the installation: it is not the installed copy, and the
/// installed copy is an older version. Running a newer download is how its user asks for the upgrade,
/// as running one with nothing installed asks for the install. Running a copy of the same or an older
/// version asks for nothing.
#[must_use]
pub fn replaces_installation() -> bool {
    let (Ok(exe), Ok(target)) = (std::env::current_exe(), install_dir()) else { return false };
    match other_installed(&exe, &target) {
        Ok(installed) => installed.is_some_and(|installed| installed < crate::update::current_version()),
        Err(e) => {
            // Not known to be older, so left alone: replacing a newer copy would be a downgrade.
            tracing::warn!("reading the installed copy's version: {e}");
            false
        }
    }
}

/// What a release up to 0.2.2 counts as: those carry no version, and every build that can ask is newer.
const UNSTAMPED: Version = Version { major: 0, minor: 0, patch: 0 };

/// The version of the copy installed in `target`, if there is one and `exe` is not it.
pub fn other_installed(exe: &Path, target: &Path) -> io::Result<Option<Version>> {
    let installed = target.join("autogamma.exe");
    if !installed.exists() || same_path(exe, &installed) {
        return Ok(None);
    }
    Ok(Some(file_version(&installed)?.unwrap_or(UNSTAMPED)))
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

/// The binaries an installation is to consist of, held in memory so that what was checked is what
/// lands. A binary it leaves out is removed when it is deployed, so none of another version stays.
#[derive(Debug, Default)]
pub struct Payload {
    files: Vec<(&'static str, Vec<u8>)>,
}

impl Payload {
    pub fn add(&mut self, name: &'static str, bytes: Vec<u8>) {
        debug_assert!(BINARIES.contains(&name));
        self.files.push((name, bytes));
    }

    pub fn files(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        self.files.iter().map(|(name, bytes)| (*name, bytes.as_slice()))
    }

    fn file(&self, name: &str) -> Option<&[u8]> {
        self.files().find_map(|(n, bytes)| (n == name).then_some(bytes))
    }
}

/// Installs (or repairs) from the running executable. Returns the installed tray executable. Needs
/// elevation.
pub fn install() -> anyhow::Result<PathBuf> {
    let (exe, target) = (std::env::current_exe()?, install_dir()?);
    // Looked at here, at the moment of replacing it, whatever the copy that asked saw: the installed
    // copy may have been updated since. One whose version cannot be read is there to be repaired.
    let this = crate::update::current_version();
    if let Ok(Some(installed)) = other_installed(&exe, &target)
        && installed > this
    {
        bail!(
            "autogamma {installed} is installed, which is newer than this copy ({this}). To go back to \
             {this}, uninstall autogamma first."
        );
    }
    let payload = manual_payload(&exe, &target)?;
    deploy(payload.as_ref())
}

/// What installing by hand from `exe` deploys to `target`: `exe` alone, as `autogamma.exe`, never a
/// file beside it. A downloaded executable sits in a folder anything can write to, and only an update
/// checks files against the signed manifest. The installed `autogamma-cli.exe`, if any, is removed
/// rather than left at another version; the next signed update brings the matching one.
///
/// `None`, leaving the files alone, when repairing from the installed copy itself, or when `exe` is the
/// build already installed (whose CLI then matches).
fn manual_payload(exe: &Path, target: &Path) -> anyhow::Result<Option<Payload>> {
    if exe.parent().is_some_and(|dir| same_path(dir, target)) {
        return Ok(None);
    }
    let image = read_image(exe)?;
    if std::fs::read(target.join("autogamma.exe")).is_ok_and(|installed| installed == image) {
        return Ok(None);
    }
    let mut payload = Payload::default();
    payload.add("autogamma.exe", image);
    Ok(Some(payload))
}

/// Reads `path` through one handle that keeps writers and renames out until it is read, so the bytes
/// are one consistent file.
fn read_image(path: &Path) -> anyhow::Result<Vec<u8>> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).with_context(|| format!("reading {}", path.display()))?;
    Ok(bytes)
}

/// Makes the install directory hold exactly `payload`'s binaries (if given), then (re)registers and
/// starts the service. Returns the installed tray executable. Needs elevation.
///
/// All or nothing: every file is staged before the service stops, and if swapping them in,
/// registering or starting fails, the previous files go back and the previous service runs again.
pub fn deploy(payload: Option<&Payload>) -> anyhow::Result<PathBuf> {
    if !is_elevated() {
        bail!("installing the service needs administrator rights");
    }
    let target = install_dir()?;
    let mut scm = Scm::open(&target)?;
    transact(payload, &target, &mut scm, rename_patiently)?;
    tracing::info!(dir = %target.display(), "installed and started the service");
    Ok(target.join("autogamma.exe"))
}

/// The service manager steps [`transact`] takes, so tests can fail each one.
trait ServiceSteps {
    /// `None` if the service is not installed, else whether it is running (or starting).
    fn running(&mut self) -> anyhow::Result<Option<bool>>;
    fn stop(&mut self) -> anyhow::Result<()>;
    /// Registers the service, or updates its registration.
    fn configure(&mut self) -> anyhow::Result<()>;
    fn start(&mut self) -> anyhow::Result<()>;
}

fn transact(
    payload: Option<&Payload>,
    target: &Path,
    scm: &mut impl ServiceSteps,
    move_into_place: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<()> {
    // Staging touches nothing that runs, so a failure here (disk full, say) changes nothing.
    let staged = payload.map(|payload| Staged::write(payload, target)).transpose()?;
    let was_running = scm.running()?;
    if was_running.is_some() {
        scm.stop()?;
    }
    let swapped = match staged.map(|staged| staged.swap_in(move_into_place)).transpose() {
        Ok(swapped) => swapped,
        Err(e) => {
            // Every file is back as it was.
            restart_previous(scm, was_running);
            return Err(e);
        }
    };
    match scm.configure().and_then(|()| scm.start()) {
        Ok(()) => {
            if let Some(swapped) = swapped {
                swapped.finish();
            }
            Ok(())
        }
        Err(e) => {
            match (swapped, was_running) {
                (Some(swapped), Some(_)) => {
                    // A service stuck starting would still hold the new executable.
                    if let Err(stop) = scm.stop() {
                        tracing::warn!("stopping the new service before rolling back: {stop:#}");
                    }
                    swapped.roll_back();
                }
                // A first install has nothing to go back to; leave the files for a repair.
                (Some(swapped), None) => swapped.finish(),
                (None, _) => {}
            }
            restart_previous(scm, was_running);
            Err(e)
        }
    }
}

/// Starts the previous installation again if it was running, after a failed install.
fn restart_previous(scm: &mut impl ServiceSteps, was_running: Option<bool>) {
    if was_running == Some(true)
        && let Err(e) = scm.start()
    {
        tracing::error!("restarting the service after a failed install: {e:#}");
    }
}

/// The real service manager. Every version registers the same executable path and arguments, so
/// putting the previous files back is enough to go back to the previous installation.
struct Scm {
    manager: ServiceManager,
    service: Option<windows_service::service::Service>,
    info: ServiceInfo,
}

impl Scm {
    const ACCESS: ServiceAccess = ServiceAccess::QUERY_STATUS
        .union(ServiceAccess::START)
        .union(ServiceAccess::STOP)
        .union(ServiceAccess::CHANGE_CONFIG)
        .union(ServiceAccess::QUERY_CONFIG);

    fn open(target: &Path) -> anyhow::Result<Self> {
        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )?;
        let service = manager.open_service(SERVICE_NAME, Self::ACCESS).ok();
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
        Ok(Self { manager, service, info })
    }

    fn service(&self) -> anyhow::Result<&windows_service::service::Service> {
        self.service.as_ref().context("the service is not registered")
    }
}

impl ServiceSteps for Scm {
    fn running(&mut self) -> anyhow::Result<Option<bool>> {
        let Some(service) = &self.service else { return Ok(None) };
        Ok(Some(service.query_status()?.current_state != ServiceState::Stopped))
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        stop_and_wait(self.service()?)
    }

    fn configure(&mut self) -> anyhow::Result<()> {
        match &self.service {
            Some(service) => service.change_config(&self.info)?,
            None => self.service = Some(self.manager.create_service(&self.info, Self::ACCESS)?),
        }
        let service = self.service()?;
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
        restrict_privileges(service)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        start_and_wait(self.service()?)
    }
}

/// Lists the installation under Settings > Apps > Installed apps, or brings its entry up to date (the
/// version, the size). The service does this each time it starts: it is the one part of every new
/// version that runs with the rights to, so an installation that a version without an entry installed
/// or updated gets one too. Needs elevation.
pub fn list_in_installed_apps() -> anyhow::Result<()> {
    // Only the installed copy speaks for the installation. A service registered from anywhere else (a
    // build being tried out) would list files that are not its own, under its own version.
    if !running_installed() {
        return Ok(());
    }
    let dir = install_dir()?;
    let size =
        BINARIES.iter().filter_map(|name| std::fs::metadata(dir.join(name)).ok()).map(|m| m.len()).sum();
    let mut entry = installed_apps::Registry::installed_apps();
    installed_apps::sync(&mut entry, &installed_apps::values(&dir, crate::VERSION, size))
        .context("listing autogamma in Installed apps")
}

/// Stops and removes the service, the installed files and the Installed apps entry. Needs elevation.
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
    remove_installation(&install_dir()?, &mut installed_apps::Registry::installed_apps(), delete_at_reboot)
}

/// Removes what is left of an installation in `dir` once its service is gone: its Installed apps entry
/// and its files. The files go even if the entry cannot.
fn remove_installation(
    dir: &Path,
    entry: &mut impl installed_apps::Store,
    at_reboot: impl FnMut(&Path),
) -> anyhow::Result<()> {
    let unlisted = entry.remove().context("removing autogamma from Installed apps");
    remove_files(dir, at_reboot);
    unlisted
}

/// Removes the installed binaries from `dir`, and `dir`. One still running (the helper itself, or the
/// tray that started it) can be renamed but not deleted, so it is renamed out of the way and
/// `at_reboot` deletes it under that name. Deleting it at the reboot under its own name would delete
/// whatever a reinstall before then put there.
fn remove_files(dir: &Path, mut at_reboot: impl FnMut(&Path)) {
    for name in BINARIES {
        let path = dir.join(name);
        if !path.exists() || std::fs::remove_file(&path).is_ok() {
            continue;
        }
        let aside = sibling(&path, &format!(".removed-{}", std::process::id()));
        match std::fs::rename(&path, &aside) {
            Ok(()) => at_reboot(&aside),
            // Left in place, where a reinstall replaces it, rather than deleted at the reboot by name.
            Err(e) => tracing::warn!("leaving {}: {e}", path.display()),
        }
    }
    if std::fs::remove_dir(dir).is_err() && dir.exists() {
        // Windows removes a folder at the reboot only if it is empty by then, so a reinstall keeps it.
        at_reboot(dir);
    }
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

/// Whether `a` and `b` are the same existing file or folder.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn start_and_wait(service: &windows_service::service::Service) -> anyhow::Result<()> {
    service.start::<&str>(&[])?;
    wait_for(service, ServiceState::Running, Duration::from_secs(20))
        .context("the service did not start; see %ProgramData%\\autogamma\\logs")
}

/// `path` with `suffix` appended to its file name (`autogamma.exe` → `autogamma.exe.new`).
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// New files written beside the ones they replace (`autogamma.exe.new`), so a write that fails
/// never leaves a half-written executable, and the binaries the payload leaves out, to be removed.
/// Dropping it deletes whatever was not swapped in.
#[derive(Debug)]
struct Staged {
    /// `(staged, target)` for every binary, in [`BINARIES`] order; no staged file removes the target.
    files: Vec<(Option<PathBuf>, PathBuf)>,
}

impl Staged {
    fn write(payload: &Payload, dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut staged = Self { files: Vec::new() };
        for &name in BINARIES {
            let to = dir.join(name);
            let path = match payload.file(name) {
                Some(bytes) => {
                    let path = sibling(&to, ".new");
                    std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
                    Some(path)
                }
                None => None,
            };
            staged.files.push((path, to));
        }
        Ok(staged)
    }

    /// Moves every staged file into place and every left-out binary aside. On failure, every target is
    /// back as it was. The current files are moved aside rather than deleted (a running executable can
    /// be renamed but not deleted), so they can come back.
    fn swap_in(
        mut self,
        mut move_into_place: impl FnMut(&Path, &Path) -> io::Result<()>,
    ) -> anyhow::Result<Swapped> {
        let mut swapped = Swapped { files: Vec::new() };
        let mut pending = std::mem::take(&mut self.files).into_iter();
        while let Some((path, to)) = pending.next() {
            let aside = to.exists().then(|| sibling(&to, &format!(".old-{}", std::process::id())));
            let result = match &aside {
                Some(aside) => {
                    std::fs::rename(&to, aside).with_context(|| format!("moving {} aside", to.display()))
                }
                None => Ok(()),
            }
            .and_then(|()| match &path {
                Some(path) => move_into_place(path, &to)
                    .with_context(|| format!("moving {} into place", path.display())),
                None => Ok(()),
            });
            if let Err(e) = result {
                // Back as it was: the file whose move failed, then everything swapped before it.
                if let Some(aside) = aside.filter(|aside| aside.exists())
                    && let Err(back) = std::fs::rename(&aside, &to)
                {
                    tracing::error!("putting {} back: {back}", to.display());
                }
                if let Some(path) = &path {
                    let _ = std::fs::remove_file(path);
                }
                swapped.roll_back();
                // The files not reached yet go back to `self`, whose drop deletes their staged copies.
                self.files.extend(pending);
                return Err(e);
            }
            swapped.files.push(Swap { to, aside, replaced: path.is_some() });
        }
        Ok(swapped)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        for path in self.files.iter().filter_map(|(path, _)| path.as_ref()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Files swapped in, with the ones they replaced still aside until [`finish`](Self::finish).
#[derive(Debug)]
#[must_use = "finish or roll back the swap"]
struct Swapped {
    files: Vec<Swap>,
}

#[derive(Debug)]
struct Swap {
    to: PathBuf,
    /// What `to` was, or `None` if it did not exist.
    aside: Option<PathBuf>,
    /// Whether a new file is at `to` now; if not, the binary was removed.
    replaced: bool,
}

impl Swapped {
    /// Deletes the replaced files, now or at the next reboot if one is still running.
    fn finish(self) {
        for swap in self.files {
            if let Some(aside) = &swap.aside {
                remove_file(aside);
            }
        }
    }

    /// Puts every replaced or removed file back, and removes files that did not exist before.
    fn roll_back(self) {
        for swap in self.files.into_iter().rev() {
            if swap.replaced {
                // The new file may be running, so it is renamed away first rather than overwritten.
                let failed = sibling(&swap.to, &format!(".failed-{}", std::process::id()));
                if let Err(e) = std::fs::rename(&swap.to, &failed) {
                    tracing::error!("taking {} back out: {e}", swap.to.display());
                    continue;
                }
                remove_file(&failed);
            }
            if let Some(aside) = &swap.aside
                && let Err(e) = std::fs::rename(aside, &swap.to)
            {
                tracing::error!("putting {} back: {e}", swap.to.display());
            }
        }
    }
}

/// Renames, retrying for about two seconds: antivirus often holds a freshly written executable open
/// while it scans it.
pub(crate) fn rename_patiently(from: &Path, to: &Path) -> io::Result<()> {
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

/// Deletes `path`, a file or an empty folder, at the next reboot.
fn delete_at_reboot(path: &Path) {
    let path_w = HSTRING::from(path.as_os_str());
    // SAFETY: valid path string; a null destination with DELAY_UNTIL_REBOOT schedules deletion.
    let scheduled = unsafe { MoveFileExW(&path_w, PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
    if let Err(e) = scheduled {
        tracing::warn!("could not schedule {} for deletion: {e}", path.display());
    }
}

/// In the service's log folder, where the unelevated tray can read it.
const HELPER_ERROR_FILE: &str = "last-setup-error.txt";

/// Called by the elevated helper with the log folder [`secure_service_log_dir`] gave it: leaves the
/// failure (or clears a stale one) where the unelevated tray can read it, since a UAC-launched process
/// has no channel back except its exit code.
///
/// [`secure_service_log_dir`]: crate::config::secure_service_log_dir
pub fn record_helper_result(log_dir: &Path, result: &anyhow::Result<()>) {
    let path = log_dir.join(HELPER_ERROR_FILE);
    match result {
        Ok(()) => {
            let _ = std::fs::remove_file(path);
        }
        Err(e) => {
            let _ = std::fs::write(path, format!("{e:#}"));
        }
    }
}

/// The last failure [`record_helper_result`] left behind.
#[must_use]
pub fn last_helper_error() -> Option<String> {
    let path = crate::config::service_log_dir().ok()?.join(HELPER_ERROR_FILE);
    std::fs::read_to_string(path).ok().filter(|s| !s.trim().is_empty())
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
    let started = {
        // Over when the call returns: SEE_MASK_NOASYNC waits for whatever it starts through COM.
        let _com = ComApartment::sta();
        // SAFETY: `info` is initialized with cbSize, and its strings outlive the call.
        unsafe { ShellExecuteExW(&raw mut info) }
    };
    if let Err(e) = started {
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
    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW};

    use super::*;
    use crate::scratch::Scratch;

    #[test]
    fn a_release_without_a_version_is_older_than_any_that_has_one() {
        let version = |s: &str| s.parse::<Version>().unwrap();
        assert!(UNSTAMPED < version("0.0.1"));
        assert!(UNSTAMPED < version("0.3.0"));
        assert!(version("0.2.10") > version("0.2.9"), "compared as numbers, not as text");
    }

    impl Scratch {
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    /// Service steps that succeed, or fail at the named step, and record what ran.
    #[derive(Default)]
    struct FakeScm {
        installed: Option<bool>,
        fail: Option<&'static str>,
        log: Vec<&'static str>,
    }

    impl FakeScm {
        fn step(&mut self, name: &'static str) -> anyhow::Result<()> {
            self.log.push(name);
            if self.fail == Some(name) {
                // A start fails only once: the previous version's restart works.
                self.fail = None;
                bail!("{name} failed");
            }
            Ok(())
        }
    }

    impl ServiceSteps for FakeScm {
        fn running(&mut self) -> anyhow::Result<Option<bool>> {
            Ok(self.installed)
        }
        fn stop(&mut self) -> anyhow::Result<()> {
            self.step("stop")
        }
        fn configure(&mut self) -> anyhow::Result<()> {
            self.step("configure")
        }
        fn start(&mut self) -> anyhow::Result<()> {
            self.step("start")
        }
    }

    fn installed(dir: &Scratch) {
        for name in BINARIES {
            std::fs::write(dir.0.join(name), b"old").unwrap();
        }
    }

    fn new_release() -> Payload {
        let mut payload = Payload::default();
        for name in BINARIES {
            payload.add(name, b"new".to_vec());
        }
        payload
    }

    fn versions(dir: &Scratch) -> Vec<String> {
        BINARIES.iter().map(|name| std::fs::read_to_string(dir.0.join(name)).unwrap()).collect()
    }

    #[test]
    fn an_update_swaps_every_file_and_leaves_nothing_behind() {
        let dir = Scratch::new("update-ok");
        installed(&dir);
        let mut scm = FakeScm { installed: Some(true), ..FakeScm::default() };
        transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap();
        assert_eq!(versions(&dir), ["new", "new"]);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"]);
        assert_eq!(scm.log, ["stop", "configure", "start"]);
    }

    #[test]
    fn a_first_install_creates_the_files() {
        let dir = Scratch::new("install-ok");
        let mut scm = FakeScm::default();
        transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap();
        assert_eq!(versions(&dir), ["new", "new"]);
        assert_eq!(scm.log, ["configure", "start"]);
    }

    #[test]
    fn a_staging_failure_changes_nothing() {
        let dir = Scratch::new("update-stage");
        installed(&dir);
        std::fs::create_dir(dir.0.join("autogamma-cli.exe.new")).unwrap(); // cannot be written
        let mut scm = FakeScm { installed: Some(true), ..FakeScm::default() };
        transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap_err();
        assert_eq!(versions(&dir), ["old", "old"]);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma-cli.exe.new", "autogamma.exe"]);
        assert!(scm.log.is_empty(), "the service was never stopped");
    }

    #[test]
    fn a_failed_swap_of_the_second_file_puts_the_first_back() {
        let dir = Scratch::new("update-swap");
        installed(&dir);
        let mut scm = FakeScm { installed: Some(true), ..FakeScm::default() };
        let mut moves = 0;
        let error = transact(Some(&new_release()), &dir.0, &mut scm, |from, to| {
            moves += 1;
            if moves == 2 { Err(io::Error::other("held by a scanner")) } else { std::fs::rename(from, to) }
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("held by a scanner"), "{error:#}");
        assert_eq!(versions(&dir), ["old", "old"]);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"]);
        assert_eq!(scm.log, ["stop", "start"], "the old service runs again");
    }

    #[test]
    fn a_failed_registration_or_start_restores_the_previous_installation() {
        for step in ["configure", "start"] {
            let dir = Scratch::new(&format!("update-{step}"));
            installed(&dir);
            let mut scm = FakeScm { installed: Some(true), fail: Some(step), ..FakeScm::default() };
            let error = transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap_err();
            assert!(format!("{error:#}").contains(step), "{error:#}");
            assert_eq!(versions(&dir), ["old", "old"], "{step}");
            assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"], "{step}");
            assert_eq!(scm.log.last(), Some(&"start"), "{step}: the old service runs again");
        }
    }

    #[test]
    fn a_stopped_service_stays_stopped_after_a_failed_update() {
        let dir = Scratch::new("update-stopped");
        installed(&dir);
        let mut scm = FakeScm { installed: Some(false), fail: Some("configure"), ..FakeScm::default() };
        transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap_err();
        assert_eq!(versions(&dir), ["old", "old"]);
        assert_eq!(scm.log, ["stop", "configure", "stop"]);
    }

    #[test]
    fn a_failed_first_install_keeps_its_files_for_a_repair() {
        let dir = Scratch::new("install-start");
        let mut scm = FakeScm { fail: Some("start"), ..FakeScm::default() };
        transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap_err();
        assert_eq!(versions(&dir), ["new", "new"]);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"]);
    }

    fn tray_only(bytes: &[u8]) -> Payload {
        let mut payload = Payload::default();
        payload.add("autogamma.exe", bytes.to_vec());
        payload
    }

    #[test]
    fn a_manual_install_takes_the_running_executable_and_nothing_beside_it() {
        let downloads = Scratch::new("manual-downloads");
        let target = Scratch::new("manual-target");
        let exe = downloads.0.join("autogamma (1).exe");
        std::fs::write(&exe, b"this build").unwrap();
        std::fs::write(downloads.0.join("autogamma.exe"), b"another build").unwrap();
        std::fs::write(downloads.0.join("autogamma-cli.exe"), b"planted").unwrap();
        installed(&target);
        let payload = manual_payload(&exe, &target.0).unwrap().expect("a different build is installed");
        assert_eq!(payload.files().collect::<Vec<_>>(), [("autogamma.exe", &b"this build"[..])]);
    }

    #[test]
    fn repairing_or_reinstalling_the_installed_build_leaves_the_files_alone() {
        let target = Scratch::new("manual-repair");
        installed(&target);
        assert!(manual_payload(&target.0.join("autogamma.exe"), &target.0).unwrap().is_none(), "repair");
        let downloads = Scratch::new("manual-same");
        let exe = downloads.0.join("autogamma.exe");
        std::fs::write(&exe, b"old").unwrap();
        assert!(manual_payload(&exe, &target.0).unwrap().is_none(), "the installed build");
    }

    #[test]
    fn the_running_image_reads_whole() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(read_image(&exe).unwrap(), std::fs::read(&exe).unwrap());
    }

    #[test]
    fn a_manual_install_over_an_installation_removes_its_cli() {
        let dir = Scratch::new("manual-over");
        installed(&dir);
        let mut scm = FakeScm { installed: Some(true), ..FakeScm::default() };
        transact(Some(&tray_only(b"new")), &dir.0, &mut scm, rename_patiently).unwrap();
        assert_eq!(dir.names(), ["autogamma.exe"]);
        assert_eq!(std::fs::read_to_string(dir.0.join("autogamma.exe")).unwrap(), "new");
        assert_eq!(scm.log, ["stop", "configure", "start"]);
    }

    #[test]
    fn a_failed_manual_install_puts_the_cli_back() {
        for step in ["configure", "start"] {
            let dir = Scratch::new(&format!("manual-{step}"));
            installed(&dir);
            let mut scm = FakeScm { installed: Some(true), fail: Some(step), ..FakeScm::default() };
            transact(Some(&tray_only(b"new")), &dir.0, &mut scm, rename_patiently).unwrap_err();
            assert_eq!(versions(&dir), ["old", "old"], "{step}");
            assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"], "{step}");
        }
    }

    #[test]
    fn an_update_brings_a_cli_that_was_not_installed() {
        let dir = Scratch::new("update-adds-cli");
        std::fs::write(dir.0.join("autogamma.exe"), b"old").unwrap();
        let mut scm = FakeScm { installed: Some(true), ..FakeScm::default() };
        transact(Some(&new_release()), &dir.0, &mut scm, rename_patiently).unwrap();
        assert_eq!(versions(&dir), ["new", "new"]);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"]);
    }

    /// A file mapped the way Windows maps a running executable: it can be renamed but not deleted.
    struct Running(HMODULE);

    impl Running {
        fn map(path: &Path) -> Self {
            let path = HSTRING::from(path.as_os_str());
            // SAFETY: a valid path; mapped as an image resource, so none of its code runs.
            Self(unsafe { LoadLibraryExW(&path, None, LOAD_LIBRARY_AS_IMAGE_RESOURCE) }.unwrap())
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            // SAFETY: a module this mapped and nothing else uses.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }

    /// What Windows does at the next reboot with the paths `remove_files` scheduled: deletes each in
    /// turn, a folder only if it is empty.
    fn reboot(scheduled: &[PathBuf]) {
        for path in scheduled {
            let _ = std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path));
        }
    }

    /// An installation in `dir` whose tray is running from it, as when the elevated helper uninstalls.
    fn installed_and_running(dir: &Scratch) -> Running {
        let tray = dir.0.join("autogamma.exe");
        // Any executable will do: it only has to be mapped as one.
        std::fs::copy(std::env::current_exe().unwrap(), &tray).unwrap();
        std::fs::write(dir.0.join("autogamma-cli.exe"), b"old").unwrap();
        let running = Running::map(&tray);
        assert!(std::fs::remove_file(&tray).is_err(), "a running executable cannot be deleted");
        running
    }

    #[test]
    fn a_reinstall_before_the_reboot_keeps_its_files() {
        let dir = Scratch::new("uninstall-reinstall");
        let running = installed_and_running(&dir);
        let mut scheduled = Vec::new();
        remove_files(&dir.0, |path| scheduled.push(path.to_owned()));
        drop(running);

        transact(Some(&new_release()), &dir.0, &mut FakeScm::default(), rename_patiently).unwrap();
        reboot(&scheduled);
        for name in BINARIES {
            assert!(dir.0.join(name).exists(), "the reboot deleted the reinstalled {name}");
        }
        assert_eq!(versions(&dir), ["new", "new"]);
    }

    #[test]
    fn a_running_copy_is_gone_after_the_reboot() {
        let dir = Scratch::new("uninstall-running");
        let running = installed_and_running(&dir);
        let mut scheduled = Vec::new();
        remove_files(&dir.0, |path| scheduled.push(path.to_owned()));
        drop(running);
        assert!(!dir.0.join("autogamma.exe").exists(), "out of the way at once");
        assert!(!dir.0.join("autogamma-cli.exe").exists(), "not running, so deleted at once");
        reboot(&scheduled);
        assert!(!dir.0.exists(), "the folder goes at the reboot too");
    }

    #[test]
    fn a_reinstall_before_the_reboot_keeps_its_folder() {
        let dir = Scratch::new("uninstall-reinstall-folder");
        let running = installed_and_running(&dir);
        let mut scheduled = Vec::new();
        remove_files(&dir.0, |path| scheduled.push(path.to_owned()));
        drop(running);
        assert_eq!(scheduled.last(), Some(&dir.0), "the folder, after what is in it");

        transact(Some(&new_release()), &dir.0, &mut FakeScm::default(), rename_patiently).unwrap();
        reboot(&scheduled);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"]);
    }

    #[test]
    fn an_uninstall_removes_the_installed_apps_entry_and_the_files() {
        let dir = Scratch::new("uninstall-entry");
        installed(&dir);
        let mut entry = installed_apps::Fake::default();
        installed_apps::sync(&mut entry, &installed_apps::values(&dir.0, "1.2.3", 6)).unwrap();
        remove_installation(&dir.0, &mut entry, |path| panic!("nothing is running: {}", path.display()))
            .unwrap();
        assert!(entry.values.is_empty(), "{entry:?}");
        assert!(!dir.0.exists());
    }

    #[test]
    fn an_uninstall_with_nothing_running_removes_everything_at_once() {
        let dir = Scratch::new("uninstall-idle");
        installed(&dir);
        let mut scheduled = Vec::new();
        remove_files(&dir.0, |path| scheduled.push(path.to_owned()));
        assert!(scheduled.is_empty(), "{scheduled:?}");
        assert!(!dir.0.exists());
    }

    #[test]
    fn a_failed_first_move_leaves_no_staged_files_behind() {
        let dir = Scratch::new("audit-first-move");
        installed(&dir);
        let mut scm = FakeScm { installed: Some(true), ..FakeScm::default() };
        transact(Some(&new_release()), &dir.0, &mut scm, |_, _| Err(io::Error::other("first move failed")))
            .unwrap_err();
        assert_eq!(versions(&dir), ["old", "old"]);
        assert_eq!(scm.log, ["stop", "start"]);
        assert_eq!(dir.names(), ["autogamma-cli.exe", "autogamma.exe"]);
    }
}
