//! Update checks, downloads and installs, driven from the tray.
//!
//! Checks and downloads run on short-lived worker threads and report back through [`Done`]; the
//! install is the elevated helper's `update` verb ([`HelperTask::Update`]). Nothing is downloaded
//! until the user chooses to update, and nothing is installed without their UAC approval.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use autogamma_release::Version;
use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_YESNO};

use super::link::LinkStatus;
use super::menu::UpdateView;
use super::{App, Done, HelperOutcome, HelperTask, message_box};
use crate::install;
use crate::update::{self, Offer, RELEASES_URL};

/// The first automatic check waits this long after start, out of sign-in's way.
const FIRST_CHECK: Duration = Duration::from_mins(2);
const CHECK_INTERVAL: Duration = Duration::from_hours(24);
/// After a failed automatic check (offline, GitHub down).
const RETRY_INTERVAL: Duration = Duration::from_hours(1);

/// A worker thread's result.
#[derive(Debug)]
pub(super) enum UpdateDone {
    Checked { manual: bool, result: anyhow::Result<Option<Offer>> },
    Downloaded { offer: Offer, result: anyhow::Result<PathBuf> },
}

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Idle,
    Checking,
    Available(Offer),
    Downloading(Version),
    /// The elevated helper is installing it; kept to offer again if that is declined or fails.
    Installing(Offer),
}

#[derive(Debug)]
pub(super) struct Updates {
    phase: Phase,
    next_check: Instant,
    /// The newest version a notification has announced, so each is announced once.
    announced: Option<Version>,
}

impl Updates {
    pub(super) fn new() -> Self {
        Self { phase: Phase::Idle, next_check: Instant::now() + FIRST_CHECK, announced: None }
    }
}

impl App {
    /// Heartbeat: starts the automatic check when it is due.
    pub(super) fn update_tick(&mut self) {
        // Without the service there is nothing to update yet; check once it is set up.
        let ready = self.config.check_for_updates && self.status != LinkStatus::NotInstalled;
        if ready && Instant::now() >= self.updates.next_check {
            self.check_for_update(false);
        }
    }

    /// Applies a change to the automatic-check setting.
    pub(super) fn update_checks_changed(&mut self) {
        if self.config.check_for_updates {
            self.updates.next_check = Instant::now();
        }
    }

    pub(super) fn check_for_update(&mut self, manual: bool) {
        if !matches!(self.updates.phase, Phase::Idle | Phase::Available(_)) {
            return;
        }
        self.updates.next_check = Instant::now() + CHECK_INTERVAL;
        let started = self.spawn_work("update-check", move || {
            update::clean_staging();
            Done::Update(UpdateDone::Checked { manual, result: update::check() })
        });
        if started {
            self.updates.phase = Phase::Checking;
        }
    }

    pub(super) fn on_update_done(&mut self, done: UpdateDone) {
        match done {
            UpdateDone::Checked { manual, result } => self.on_checked(manual, result),
            UpdateDone::Downloaded { offer, result } => self.on_downloaded(offer, result),
        }
    }

    fn on_checked(&mut self, manual: bool, result: anyhow::Result<Option<Offer>>) {
        self.updates.phase = Phase::Idle;
        match result {
            Ok(Some(offer)) => {
                let version = offer.version();
                tracing::info!(%version, "update available");
                let new = self.updates.announced.is_none_or(|seen| version > seen);
                self.updates.announced = Some(version);
                self.updates.phase = Phase::Available(offer);
                if manual {
                    let text = format!(
                        "autogamma {version} is available (you have {}).\n\nUpdate now? Windows will ask for \
                         administrator approval.",
                        crate::VERSION
                    );
                    if message_box(self.hwnd, &text, MB_YESNO | MB_ICONINFORMATION) == IDYES.0 {
                        self.install_update();
                    }
                } else if new {
                    self.balloon(
                        &format!("autogamma {version} is available"),
                        &format!("Click the icon and choose \"Update to autogamma {version}\"."),
                        false,
                    );
                }
            }
            Ok(None) => {
                tracing::debug!("no newer release");
                if manual {
                    self.balloon(
                        "autogamma is up to date",
                        &format!("Version {} is the latest.", crate::VERSION),
                        false,
                    );
                }
            }
            Err(e) => {
                tracing::warn!("checking for updates: {e:#}");
                if manual {
                    self.balloon("Could not check for updates", &format!("{e:#}"), true);
                } else {
                    self.updates.next_check = Instant::now() + RETRY_INTERVAL;
                }
            }
        }
    }

    /// Downloads the available release, then installs it through the elevated helper.
    pub(super) fn install_update(&mut self) {
        if self.helper.is_some() {
            return;
        }
        let Phase::Available(offer) = std::mem::take(&mut self.updates.phase) else { return };
        let version = offer.version();
        let job = offer.clone();
        let started = self.spawn_work("update-download", move || {
            let result = update::download(&job);
            Done::Update(UpdateDone::Downloaded { offer: job, result })
        });
        self.updates.phase = if started { Phase::Downloading(version) } else { Phase::Available(offer) };
    }

    fn on_downloaded(&mut self, offer: Offer, result: anyhow::Result<PathBuf>) {
        let version = offer.version();
        match result {
            Ok(dir) => {
                tracing::info!(%version, dir = %dir.display(), "update downloaded");
                self.updates.phase = if self.start_helper(HelperTask::Update { dir }) {
                    Phase::Installing(offer)
                } else {
                    Phase::Available(offer)
                };
            }
            Err(e) => {
                tracing::error!(%version, "downloading the update: {e:#}");
                self.updates.phase = Phase::Available(offer);
                let text = format!("autogamma {version} could not be downloaded.\n\n{e:#}");
                message_box(self.hwnd, &text, MB_OK | MB_ICONERROR);
            }
        }
    }

    /// The elevated helper finished installing (or was declined).
    pub(super) fn on_update_installed(&mut self, outcome: &HelperOutcome) {
        let Phase::Installing(offer) = std::mem::take(&mut self.updates.phase) else { return };
        if let HelperOutcome::Exited(0) = outcome {
            tracing::info!(version = %offer.version(), "updated; handing over");
            match install::install_dir() {
                // The installed copy is new even if it is this very path: always hand over.
                Ok(dir) => self.handover(&dir.join("autogamma.exe"), &["--updated"]),
                Err(e) => tracing::error!("locating the installation: {e}"),
            }
            return;
        }
        let version = offer.version();
        self.updates.phase = Phase::Available(offer);
        if let Some(detail) = outcome.failure() {
            let text = format!("autogamma {version} could not be installed.\n\n{detail}");
            message_box(self.hwnd, &text, MB_OK | MB_ICONERROR);
        }
    }

    /// The available release's notes, or the release list.
    pub(super) fn release_notes_url(&self) -> String {
        match &self.updates.phase {
            Phase::Available(offer) | Phase::Installing(offer) => offer.notes_url(),
            _ => RELEASES_URL.to_owned(),
        }
    }

    /// The menu's view of updates; `None` until the service is set up.
    pub(super) fn update_view(&self) -> Option<UpdateView> {
        if self.status == LinkStatus::NotInstalled {
            return None;
        }
        let (activity, available) = match &self.updates.phase {
            Phase::Idle => (None, None),
            Phase::Checking => (Some("Checking for updates…".to_owned()), None),
            Phase::Available(offer) => (None, Some(offer.version().to_string())),
            Phase::Downloading(version) => (Some(format!("Downloading autogamma {version}…")), None),
            Phase::Installing(offer) => (Some(format!("Installing autogamma {}…", offer.version())), None),
        };
        Some(UpdateView {
            current: crate::VERSION.to_owned(),
            available,
            activity,
            automatic: self.config.check_for_updates,
        })
    }
}
