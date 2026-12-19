//! The elevated helper: setting up, repairing, upgrading and removing the installation, and handing
//! over to the installed copy afterwards. Also `autogamma uninstall`, which Settings > Apps > Installed
//! apps runs, and the upgrade a newer download does when it is run while the installed copy is up.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
};

use super::link::LinkStatus;
use super::modal::{Dialog, FollowUp};
use super::{App, Done, claim_instance, close_running, message_box};
use crate::install::{self, autostart};

/// What the elevated helper (this executable, run as administrator) is asked to do.
#[derive(Debug)]
pub(super) enum HelperTask {
    /// A first-time install also turns on Start with Windows. `automatic`: the tray asked on its own,
    /// not the user from the menu. Automatic and not a first install: a newer download replacing an
    /// older installation.
    Install { first_install: bool, automatic: bool },
    /// The elevated part of uninstalling: the service, the installed files, the Installed apps entry.
    Uninstall,
    /// Install the release staged in `dir`.
    Update { dir: PathBuf },
}

impl HelperTask {
    fn arguments(&self) -> String {
        match self {
            Self::Install { .. } => "install".to_owned(),
            // Only the elevated half: `uninstall` alone is the whole uninstall, which Installed apps runs
            // and which runs this.
            Self::Uninstall => "uninstall --elevated".to_owned(),
            // Windows paths cannot contain quotes, and `dir` does not end in a backslash.
            Self::Update { dir } => format!("update \"{}\"", dir.display()),
        }
    }
}

#[derive(Debug)]
pub(super) enum HelperOutcome {
    Exited(u32),
    /// The user said no to the UAC prompt.
    Declined,
    FailedToRun(String),
}

impl HelperOutcome {
    /// Runs the elevated helper with `arguments` (UAC prompt) and waits for it. Blocks: off the UI
    /// thread in the tray.
    fn run(arguments: &str) -> Self {
        match install::run_elevated(arguments) {
            Ok(Some(code)) => Self::Exited(code),
            Ok(None) => Self::Declined,
            Err(e) => {
                tracing::error!("running the elevated helper: {e:#}");
                Self::FailedToRun(format!("{e:#}"))
            }
        }
    }

    /// What went wrong, for the user; `None` on success or when declined.
    pub(super) fn failure(&self) -> Option<String> {
        match self {
            Self::Exited(0) | Self::Declined => None,
            Self::Exited(_) => {
                Some(install::last_helper_error().unwrap_or_else(|| "See the log folder.".into()))
            }
            Self::FailedToRun(e) => Some(e.clone()),
        }
    }
}

impl App {
    /// Runs the elevated helper for `task` (UAC prompt). False if one is already running.
    pub(super) fn start_helper(&mut self, task: HelperTask) -> bool {
        if self.helper.is_some() {
            return false;
        }
        let arguments = task.arguments();
        let started =
            self.spawn_work("elevated-helper", move || Done::Helper(HelperOutcome::run(&arguments)));
        if started {
            self.helper = Some(task);
        }
        started
    }

    /// The service was not there when this run first looked (see [`FirstLook`]).
    pub(super) fn on_service_missing(&mut self) {
        if install::running_installed() {
            // An installation that lost its service. This copy starts at sign-in, and a permission
            // prompt then would come out of nowhere: the icon and menu say what to do instead.
            self.balloon(
                "autogamma is not set up",
                "Its background service is missing. Click the icon and choose \"Set up background service\" \
                 (asks for administrator approval).",
                true,
            );
        } else {
            // A downloaded copy, run to install autogamma: that is what it is for.
            self.start_helper(HelperTask::Install { first_install: true, automatic: true });
        }
    }

    /// The service was there when this run first looked. A newer copy than the installed one, run from
    /// somewhere else, is there to replace it (see [`install::replaces_installation`]).
    pub(super) fn on_service_found(&mut self) {
        if install::replaces_installation() {
            self.start_helper(HelperTask::Install { first_install: false, automatic: true });
        }
    }

    /// Sets the service up, or repairs it, for the user who asked.
    pub(super) fn set_up_service(&mut self) {
        let first_install = self.status == LinkStatus::NotInstalled && !install::running_installed();
        self.start_helper(HelperTask::Install { first_install, automatic: false });
    }

    pub(super) fn on_helper_done(&mut self, outcome: &HelperOutcome) {
        let Some(task) = self.helper.take() else { return };
        tracing::info!(?task, ?outcome, "elevated helper finished");
        match (task, outcome) {
            (HelperTask::Update { .. }, _) => self.on_update_installed(outcome),
            // The user did not ask for that prompt: say what declining it means, and offer it once more.
            // A prompt they ask for themselves and decline is their answer, and nothing follows it.
            (HelperTask::Install { automatic: true, first_install }, HelperOutcome::Declined) => {
                let text = if first_install { SETUP_DECLINED } else { UPGRADE_DECLINED };
                self.modals.dialog(Dialog::Ask { text: text.into(), then: FollowUp::SetupService });
            }
            (_, HelperOutcome::Declined) => {}
            (HelperTask::Uninstall, HelperOutcome::Exited(0)) => {
                // As `uninstall` does after Installed apps runs it: without the service there is nothing
                // to decide with, so leave cleanly.
                let _ = autostart::disable();
                self.exit();
            }
            (HelperTask::Install { first_install, .. }, HelperOutcome::Exited(0)) => {
                self.after_install(first_install);
            }
            (HelperTask::Uninstall, outcome) => {
                let text = uninstall_failed(&outcome.failure().unwrap_or_default());
                self.modals.dialog(Dialog::Error(text));
            }
            (HelperTask::Install { .. }, outcome) => {
                let detail = outcome.failure().unwrap_or_default();
                let text = format!(
                    "The background service could not be set up.\n\n{detail}\n\nTo try again, click the \
                     autogamma icon in the notification area."
                );
                self.modals.dialog(Dialog::Error(text));
            }
        }
    }

    fn after_install(&mut self, first_install: bool) {
        let Ok(installed) = install::install_dir().map(|d| d.join("autogamma.exe")) else { return };
        keep_autostart(&installed, first_install);
        if install::running_installed() {
            self.balloon("autogamma is set up", "Gamma now follows what each display shows.", false);
        } else {
            tracing::info!(path = %installed.display(), "handing over to the installed copy");
            self.handover(&installed, &[]);
        }
    }

    /// Starts `exe` and exits, leaving the ramps as they are for it to adopt.
    pub(super) fn handover(&mut self, exe: &Path, args: &[&str]) {
        // Release the single-instance mutex first so the new copy can start.
        drop(self.instance_mutex.take());
        let Err(error) = std::process::Command::new(exe).args(args).spawn() else {
            // The ramps are the new copy's now.
            self.leaving = true;
            self.remove_shell_icon();
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(self.hwnd) };
            return;
        };
        tracing::error!("starting {}: {error}", exe.display());
        // Carry on as the running copy, which must hold the mutex again so no second tray can start.
        match claim_instance() {
            Ok(Some(mutex)) => self.instance_mutex = Some(mutex),
            Ok(None) => {
                tracing::warn!("another autogamma started meanwhile; leaving it in charge");
                self.exit();
                return;
            }
            Err(e) => tracing::error!("{e:#}"),
        }
        self.balloon(
            "autogamma could not restart",
            &format!("Starting {} failed: {error}. Quit autogamma and start it again.", exe.display()),
            true,
        );
    }
}

/// Start with Windows, pointed at the installed copy: on after a first install, and as the user left
/// it after a repair or an upgrade.
fn keep_autostart(installed: &Path, first_install: bool) {
    if (first_install || autostart::is_enabled())
        && let Err(e) = autostart::enable(installed)
    {
        tracing::warn!("enabling Start with Windows: {e}");
    }
}

/// After the first-run permission prompt was declined.
const SETUP_DECLINED: &str = "autogamma is not set up yet, so it is not correcting anything. It needs a small \
                              background service to tell HDR apps from SDR ones.\n\nSet it up now? Windows \
                              will ask for administrator approval. You can also do it later from the \
                              autogamma icon in the notification area.";

/// After the permission prompt of a newer download, run with the installed copy's tray closed, was
/// declined. This copy carries on as the tray.
const UPGRADE_DECLINED: &str = "The installed autogamma is an older version, and it was not updated. This \
                                newer copy is running in its place for now.\n\nUpdate the installed copy? \
                                Windows will ask for administrator approval.";

fn uninstall_failed(detail: &str) -> String {
    format!("autogamma could not be uninstalled.\n\n{detail}")
}

/// Whether the tray has learnt yet if the service is installed. It learns once a run, so setup or an
/// upgrade starts on its own at most once a run, and setup never once the service has been there: not
/// after it was uninstalled from the menu or from Installed apps.
#[derive(Debug, Default)]
pub(super) struct FirstLook {
    done: bool,
}

/// What the first look found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Service {
    Missing,
    Found,
}

impl FirstLook {
    /// What `status` tells about the service, if it is the first status that tells.
    pub(super) fn service(&mut self, status: &LinkStatus) -> Option<Service> {
        if self.done || *status == LinkStatus::Connecting {
            return None;
        }
        self.done = true;
        Some(if *status == LinkStatus::NotInstalled { Service::Missing } else { Service::Found })
    }
}

/// A newer download run while a tray is up, so not as the tray itself: upgrades the installation (UAC
/// prompt), then closes that tray and starts the installed copy in its place. A declined prompt changes
/// nothing and says nothing; a failure says what failed. Returns the exit code.
pub(super) fn upgrade_under_running_tray() -> i32 {
    let outcome =
        HelperOutcome::run(&HelperTask::Install { first_install: false, automatic: true }.arguments());
    tracing::info!(?outcome, "upgrading the installation from a newer download");
    let failure = match outcome {
        // Only now: after a declined prompt or a failure, the running copy carries on as it was.
        HelperOutcome::Exited(0) => {
            close_running();
            match start_installed() {
                Ok(()) => return 0,
                Err(e) => format!("autogamma was updated, but the new version did not start.\n\n{e:#}"),
            }
        }
        outcome => match outcome.failure() {
            Some(detail) => format!("autogamma could not be updated.\n\n{detail}"),
            None => return 0,
        },
    };
    message_box(None, &failure, MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST);
    1
}

/// Starts the installed copy's tray, with Start with Windows as the user left it.
fn start_installed() -> anyhow::Result<()> {
    let installed = install::install_dir()?.join("autogamma.exe");
    keep_autostart(&installed, false);
    std::process::Command::new(&installed)
        .spawn()
        .with_context(|| format!("starting {}", installed.display()))?;
    Ok(())
}

/// `autogamma uninstall`: what Settings > Apps > Installed apps runs, without administrator rights.
/// Asks for them (UAC prompt) to remove the service, the installed files and the Installed apps entry,
/// then turns off this user's Start with Windows and closes the tray, as the tray's own Uninstall does.
/// A declined prompt changes nothing and says nothing; a failure says what failed, unless `quiet`.
/// True once uninstalled.
pub fn uninstall(quiet: bool) -> bool {
    let outcome = HelperOutcome::run(&HelperTask::Uninstall.arguments());
    tracing::info!(?outcome, "uninstall");
    if let HelperOutcome::Exited(0) = outcome {
        if let Err(e) = autostart::disable() {
            tracing::warn!("turning off Start with Windows: {e}");
        }
        close_running();
        return true;
    }
    if let Some(detail) = outcome.failure()
        && !quiet
    {
        // In front: Installed apps, which started this, may have the foreground.
        message_box(None, &uninstall_failed(&detail), MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_helper_that_failed_has_something_to_report() {
        // An update that installed hands over to the new version, which starts without a word.
        assert_eq!(HelperOutcome::Exited(0).failure(), None);
        assert_eq!(HelperOutcome::Declined.failure(), None, "the user said no to the prompt");
        let failed = HelperOutcome::FailedToRun("the file cannot be found".into());
        assert_eq!(failed.failure().as_deref(), Some("the file cannot be found"));
    }

    #[test]
    fn setup_starts_on_its_own_only_when_the_first_look_finds_no_service() {
        let mut first = FirstLook::default();
        assert_eq!(first.service(&LinkStatus::Connecting), None, "not known yet");
        assert_eq!(first.service(&LinkStatus::NotInstalled), Some(Service::Missing));
        // Declined, or set up and handed over: either way, never again this run.
        assert_eq!(first.service(&LinkStatus::Connecting), None);
        assert_eq!(first.service(&LinkStatus::NotInstalled), None);
    }

    #[test]
    fn a_service_that_was_there_is_found_once_and_never_starts_setup() {
        for there in [
            LinkStatus::Connected { service_version: "1.0.0".into() },
            LinkStatus::NotRunning,
            // An older service under a newer download: the case an upgrade is for.
            LinkStatus::Failed("version mismatch".into()),
        ] {
            let mut first = FirstLook::default();
            assert_eq!(first.service(&there), Some(Service::Found), "{there:?}");
            // An upgrade that was declined is not asked for again this run.
            assert_eq!(first.service(&there), None, "{there:?}");
            // Uninstalled from the menu or from Installed apps while this tray runs.
            assert_eq!(first.service(&LinkStatus::Connecting), None, "{there:?}");
            assert_eq!(first.service(&LinkStatus::NotInstalled), None, "{there:?}");
        }
    }

    #[test]
    fn the_elevated_uninstall_is_not_the_whole_uninstall() {
        // `autogamma uninstall` runs `autogamma uninstall --elevated`, never itself.
        assert_eq!(HelperTask::Uninstall.arguments(), "uninstall --elevated");
    }
}
