//! The elevated helper: setting up, repairing and removing the service, and handing over to the
//! installed copy afterwards.

use std::path::{Path, PathBuf};

use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, MB_ICONERROR, MB_OK};

use super::{App, Done, claim_instance, message_box};
use crate::install::{self, autostart};

/// What the elevated helper (this executable, run as administrator) is asked to do.
#[derive(Debug)]
pub(super) enum HelperTask {
    /// A first-time install also turns on Start with Windows.
    Install {
        first_install: bool,
    },
    Uninstall,
    /// Install the release staged in `dir`.
    Update {
        dir: PathBuf,
    },
}

impl HelperTask {
    fn arguments(&self) -> String {
        match self {
            Self::Install { .. } => "install".to_owned(),
            Self::Uninstall => "uninstall".to_owned(),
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
        let started = self.spawn_work("elevated-helper", move || {
            Done::Helper(match install::run_elevated(&arguments) {
                Ok(Some(code)) => HelperOutcome::Exited(code),
                Ok(None) => HelperOutcome::Declined,
                Err(e) => {
                    tracing::error!("running the elevated helper: {e:#}");
                    HelperOutcome::FailedToRun(format!("{e:#}"))
                }
            })
        });
        if started {
            self.helper = Some(task);
        }
        started
    }

    pub(super) fn on_helper_done(&mut self, outcome: &HelperOutcome) {
        let Some(task) = self.helper.take() else { return };
        tracing::info!(?task, ?outcome, "elevated helper finished");
        match (task, outcome) {
            (HelperTask::Update { .. }, _) => self.on_update_installed(outcome),
            (_, HelperOutcome::Declined) => {}
            (HelperTask::Uninstall, HelperOutcome::Exited(0)) => {
                // Without the service there is nothing to decide with: leave cleanly.
                let _ = autostart::disable();
                self.exit();
            }
            (HelperTask::Install { first_install }, HelperOutcome::Exited(0)) => {
                self.after_install(first_install);
            }
            (task, outcome) => {
                let what = if matches!(task, HelperTask::Uninstall) { "removed" } else { "set up" };
                let detail = outcome.failure().unwrap_or_default();
                message_box(
                    self.hwnd,
                    &format!("The background service could not be {what}.\n\n{detail}"),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    }

    fn after_install(&mut self, first_install: bool) {
        let Ok(installed) = install::install_dir().map(|d| d.join("autogamma.exe")) else { return };
        // A first install starts with Windows by default; later repairs keep the user's choice but
        // repoint it at the installed copy.
        if (first_install || autostart::is_enabled())
            && let Err(e) = autostart::enable(&installed)
        {
            tracing::warn!("enabling Start with Windows: {e}");
        }
        let current = std::env::current_exe().ok();
        let running_installed = current.as_deref().is_some_and(|c| same_file(c, &installed));
        if running_installed {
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

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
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
}
