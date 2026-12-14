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
use super::state::{StateFile, TrayState};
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
    /// Holds the update found earlier, if any, to offer again should this check fail.
    Checking(Option<Offer>),
    Available(Offer),
    Downloading(Version),
    /// The elevated helper is installing it; kept to offer again if that is declined or fails.
    Installing(Offer),
}

/// What a finished check found, for the user.
#[derive(Debug)]
enum Checked {
    /// `version` can be installed; `new` if no notification has announced it yet.
    Available {
        version: Version,
        new: bool,
    },
    /// Nothing newer than this build.
    Latest,
    Failed(anyhow::Error),
}

#[derive(Debug)]
pub(super) struct Updates {
    phase: Phase,
    next_check: Instant,
    /// The newest version a notification has announced, so each is announced once. Kept in `state`:
    /// the tray starts at every sign-in, and would otherwise announce the same release each time.
    announced: Option<Version>,
    /// Where `announced` is kept between runs, if anywhere.
    state: Option<StateFile>,
}

impl Updates {
    pub(super) fn new(state: Option<StateFile>) -> Self {
        let announced = state.as_ref().and_then(|file| file.load().announced_update);
        Self { phase: Phase::Idle, next_check: Instant::now() + FIRST_CHECK, announced, state }
    }

    /// `version` was found: true if no notification has announced it yet, and from now on it has.
    fn announce(&mut self, version: Version) -> bool {
        if self.announced.is_some_and(|seen| version <= seen) {
            return false;
        }
        self.announced = Some(version);
        if let Some(file) = &self.state
            && let Err(e) = file.save(&TrayState { announced_update: Some(version) })
        {
            tracing::warn!("remembering that autogamma {version} was announced: {e}");
        }
        true
    }

    /// A check started.
    fn checking(&mut self) {
        let known = match std::mem::take(&mut self.phase) {
            Phase::Available(offer) => Some(offer),
            _ => None,
        };
        self.phase = Phase::Checking(known);
    }

    /// The check finished with `result`.
    fn checked(&mut self, result: anyhow::Result<Option<Offer>>) -> Checked {
        let known = match std::mem::take(&mut self.phase) {
            Phase::Checking(known) => known,
            _ => None,
        };
        match result {
            Ok(Some(offer)) => {
                let version = offer.version();
                self.phase = Phase::Available(offer);
                Checked::Available { version, new: self.announce(version) }
            }
            Ok(None) => Checked::Latest,
            // No answer (offline, rate-limited) says nothing about the release found earlier, which is
            // still signed, newer and installable: the menu keeps offering it. The failure itself
            // leaves nothing in the menu; an automatic check is retried within the hour.
            Err(e) => {
                if let Some(offer) = known {
                    self.phase = Phase::Available(offer);
                }
                Checked::Failed(e)
            }
        }
    }

    /// The menu's view of updates.
    fn view(&self, automatic: bool) -> UpdateView {
        let (activity, available) = match &self.phase {
            Phase::Idle => (None, None),
            Phase::Checking(_) => (Some("Checking for updates…".to_owned()), None),
            Phase::Available(offer) => (None, Some(offer.version().to_string())),
            Phase::Downloading(version) => (Some(format!("Downloading autogamma {version}…")), None),
            Phase::Installing(offer) => (Some(format!("Installing autogamma {}…", offer.version())), None),
        };
        UpdateView { current: crate::VERSION.to_owned(), available, activity, automatic }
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
            self.updates.checking();
        }
    }

    pub(super) fn on_update_done(&mut self, done: UpdateDone) {
        match done {
            UpdateDone::Checked { manual, result } => self.on_checked(manual, result),
            UpdateDone::Downloaded { offer, result } => self.on_downloaded(offer, result),
        }
    }

    fn on_checked(&mut self, manual: bool, result: anyhow::Result<Option<Offer>>) {
        match self.updates.checked(result) {
            Checked::Available { version, new } => {
                tracing::info!(%version, "update available");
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
            Checked::Latest => {
                tracing::debug!("no newer release");
                if manual {
                    self.balloon(
                        "autogamma is up to date",
                        &format!("Version {} is the latest.", crate::VERSION),
                        false,
                    );
                }
            }
            Checked::Failed(e) => {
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
        (self.status != LinkStatus::NotInstalled).then(|| self.updates.view(self.config.check_for_updates))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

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
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    /// A tray starting up with its state file in `dir`.
    fn start(dir: &Path) -> Updates {
        Updates::new(Some(StateFile::at(dir.join("state.toml"))))
    }

    #[test]
    fn an_update_is_announced_once_across_restarts() {
        let dir = Scratch::new("announced-once");
        let mut updates = start(&dir.0);
        assert!(updates.announce(version("9.0.0")));
        assert!(!updates.announce(version("9.0.0")), "the next day's check");

        // Signing in again starts a new tray: the same release stays quiet, an older one too.
        let mut updates = start(&dir.0);
        assert!(!updates.announce(version("9.0.0")));
        assert!(!updates.announce(version("8.9.9")));
        assert!(updates.announce(version("9.0.1")));
        assert!(!start(&dir.0).announce(version("9.0.1")));
    }

    #[test]
    fn without_a_state_file_an_update_is_still_announced_once_per_run() {
        let mut updates = Updates::new(None);
        assert!(updates.announce(version("9.0.0")));
        assert!(!updates.announce(version("9.0.0")));

        // A state file that cannot be written (a folder in its place) is no different.
        let dir = Scratch::new("announced-unwritable");
        std::fs::create_dir(dir.0.join("state.toml")).unwrap();
        let mut updates = start(&dir.0);
        assert!(updates.announce(version("9.0.0")));
        assert!(!updates.announce(version("9.0.0")));
    }

    /// Runs a check that ends with `result`, as its worker thread reports it.
    fn check(updates: &mut Updates, result: anyhow::Result<Option<&str>>) -> Checked {
        updates.checking();
        updates.checked(result.map(|found| found.map(|v| Offer::of(version(v)))))
    }

    /// What the menu offers to install, and its activity line.
    fn offered(updates: &Updates) -> (Option<String>, Option<String>) {
        let view = updates.view(true);
        (view.available, view.activity)
    }

    #[test]
    fn a_failed_check_keeps_offering_a_known_update() {
        let mut updates = Updates::new(None);
        assert!(matches!(check(&mut updates, Ok(Some("9.0.0"))), Checked::Available { new: true, .. }));
        updates.checking();
        assert_eq!(offered(&updates), (None, Some("Checking for updates…".into())));

        let failed = updates.checked(Err(anyhow::anyhow!("no network")));
        assert!(matches!(failed, Checked::Failed(_)), "{failed:?}");
        // The failure leaves no trace in the menu, and the update is still there to install.
        assert_eq!(offered(&updates), (Some("9.0.0".into()), None));
        assert!(matches!(&updates.phase, Phase::Available(offer) if offer.version() == version("9.0.0")));

        let again = check(&mut updates, Ok(Some("9.0.0")));
        assert!(matches!(again, Checked::Available { new: false, .. }), "{again:?}");
    }

    #[test]
    fn a_failed_check_without_a_known_update_offers_nothing() {
        let mut updates = Updates::new(None);
        assert!(matches!(check(&mut updates, Err(anyhow::anyhow!("rate limited"))), Checked::Failed(_)));
        assert_eq!(offered(&updates), (None, None));
    }

    #[test]
    fn a_check_that_finds_nothing_newer_withdraws_a_known_update() {
        let mut updates = Updates::new(None);
        check(&mut updates, Ok(Some("9.0.0")));
        assert!(matches!(check(&mut updates, Ok(None)), Checked::Latest));
        assert_eq!(offered(&updates), (None, None));
    }
}
