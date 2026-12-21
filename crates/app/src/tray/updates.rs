//! Update checks, downloads and installs, driven from the tray.
//!
//! Checks and downloads run on short-lived worker threads and report back through [`Done`]; the
//! install is the elevated helper's `update` verb ([`HelperTask::Update`]). Nothing is downloaded
//! until the user chooses to update, and nothing is installed without their UAC approval.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use autogamma_release::Version;
use windows::Win32::UI::Shell::FOLDERID_LocalAppData;

use super::link::LinkStatus;
use super::menu::UpdateView;
use super::modal::{Dialog, FollowUp};
use super::{App, Done, HelperOutcome, HelperTask};
use crate::config::{APP_DIR, Config, ConfigFile};
use crate::fs::write_atomically;
use crate::install;
use crate::update::{self, Offer, RELEASES_URL};
use crate::win::known_folder;

/// The first automatic check waits this long after start, out of sign-in's way, and a check due
/// during sleep this long after waking, once the network is back.
const FIRST_CHECK: Duration = Duration::from_mins(2);
const CHECK_INTERVAL: Duration = Duration::from_hours(24);
/// After a failed automatic check (offline, GitHub down).
const RETRY_INTERVAL: Duration = Duration::from_hours(1);
/// The file below `%LOCALAPPDATA%\autogamma` that holds the newest version announced.
const ANNOUNCED_FILE: &str = "announced-update.txt";

/// Where the newest version announced is kept between runs. Local, not roaming: what one machine's
/// tray has said means nothing to another's.
pub(super) fn announced_file() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join(APP_DIR).join(ANNOUNCED_FILE))
}

/// The version kept in `path`. Best effort: a missing or unreadable file only means a notification
/// may show a second time.
fn load_announced(path: &Path) -> Option<Version> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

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
    /// The newest version a notification has announced, so each is announced once. Kept in
    /// `announced_file`: the tray starts at every sign-in, and would otherwise announce the same
    /// release each time.
    announced: Option<Version>,
    /// Where `announced` is kept between runs, if anywhere.
    announced_file: Option<PathBuf>,
}

impl Updates {
    pub(super) fn new(announced_file: Option<PathBuf>) -> Self {
        let announced = announced_file.as_deref().and_then(load_announced);
        Self { phase: Phase::Idle, next_check: Instant::now() + FIRST_CHECK, announced, announced_file }
    }

    /// The system woke from sleep at `now`: a check that came due meanwhile would run before the
    /// network is back, fail, and wait an hour to try again.
    pub(super) fn resumed(&mut self, now: Instant) {
        self.next_check = self.next_check.max(now + FIRST_CHECK);
    }

    /// `version` was found: true if no notification has announced it yet, and from now on it has.
    fn announce(&mut self, version: Version) -> bool {
        if self.announced.is_some_and(|seen| version <= seen) {
            return false;
        }
        self.announced = Some(version);
        if let Some(path) = &self.announced_file
            && let Err(e) = write_atomically(path, &version.to_string())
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

    /// The check finished with `result`. A release it found is announced if `announce`, and counts as
    /// announced from then on. `None` if the update on offer was chosen while it ran: that goes on, and
    /// the check changes nothing.
    fn checked(&mut self, result: anyhow::Result<Option<Offer>>, announce: bool) -> Option<Checked> {
        let known = match std::mem::take(&mut self.phase) {
            Phase::Checking(known) => known,
            phase => {
                self.phase = phase;
                return None;
            }
        };
        match result {
            Ok(Some(offer)) => {
                let version = offer.version();
                self.phase = Phase::Available(offer);
                Some(Checked::Available { version, new: announce && self.announce(version) })
            }
            Ok(None) => Some(Checked::Latest),
            // No answer (offline, rate-limited) says nothing about the release found earlier, which is
            // still signed, newer and installable: the menu keeps offering it. The failure itself
            // leaves nothing in the menu; an automatic check is retried within the hour.
            Err(e) => {
                if let Some(offer) = known {
                    self.phase = Phase::Available(offer);
                }
                Some(Checked::Failed(e))
            }
        }
    }

    /// The release to install when the user chooses `version`: the one on offer, if it still is
    /// `version`. A check may have found a newer one since, which the menu offers next. Also while a
    /// check runs: the menu or the question that offered it may have opened before the check started.
    fn chosen(&self, version: Version) -> Option<Offer> {
        match &self.phase {
            Phase::Available(offer) | Phase::Checking(Some(offer)) if offer.version() == version => {
                Some(offer.clone())
            }
            _ => None,
        }
    }

    /// The menu's view of updates.
    fn view(&self, automatic: bool) -> UpdateView {
        let (activity, available) = match &self.phase {
            Phase::Idle => (None, None),
            Phase::Checking(_) => (Some("Checking for updates…".to_owned()), None),
            Phase::Available(offer) => (None, Some(offer.version())),
            Phase::Downloading(version) => (Some(format!("Downloading autogamma {version}…")), None),
            Phase::Installing(offer) => (Some(format!("Installing autogamma {}…", offer.version())), None),
        };
        UpdateView { current: crate::VERSION.to_owned(), available, activity, automatic }
    }
}

/// Whether automatic checks run: `config` asks for them, and is the user's. While the settings file
/// does not load (`settings_loaded` false), the tray runs on settings that may not be: at startup the
/// defaults, which check, when the file may turn checks off. A file that loads but cannot be saved to
/// stops nothing. Without the service there is nothing to update yet; checks start once it is set up.
fn checks_automatically(config: &Config, settings_loaded: bool, status: &LinkStatus) -> bool {
    config.check_for_updates && settings_loaded && *status != LinkStatus::NotInstalled
}

impl App {
    /// Heartbeat: starts the automatic check when it is due.
    pub(super) fn update_tick(&mut self) {
        let loaded = self.config_file.as_ref().is_none_or(ConfigFile::loaded);
        let ready = checks_automatically(&self.config, loaded, &self.status);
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
        // A check that was already out when automatic checks were turned off only lists what it
        // found in the menu.
        let announce = manual || self.config.check_for_updates;
        let Some(checked) = self.updates.checked(result, announce) else {
            tracing::debug!("an update was chosen while checking; the check changes nothing");
            return;
        };
        match checked {
            Checked::Available { version, new } => {
                tracing::info!(%version, "update available");
                if manual {
                    let text = format!(
                        "autogamma {version} is available (you have {}).\n\nUpdate now? Windows will ask for \
                         administrator approval.",
                        crate::VERSION
                    );
                    self.modals.dialog(Dialog::Ask { text, then: FollowUp::InstallUpdate(version) });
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

    /// Downloads release `version`, which the menu or a dialog offered, then installs it through the
    /// elevated helper. Only while it is still the release on offer (see [`Updates::chosen`]).
    pub(super) fn install_update(&mut self, version: Version) {
        if self.helper.is_some() {
            return;
        }
        let Some(job) = self.updates.chosen(version) else {
            tracing::info!(%version, "not updating: no longer the update on offer");
            return;
        };
        let started = self.spawn_work("update-download", move || {
            let result = update::download(&job);
            Done::Update(UpdateDone::Downloaded { offer: job, result })
        });
        if started {
            self.updates.phase = Phase::Downloading(version);
        }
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
                self.modals.dialog(Dialog::Error(text));
            }
        }
    }

    /// The elevated helper finished installing (or was declined).
    pub(super) fn on_update_installed(&mut self, outcome: &HelperOutcome) {
        let phase = std::mem::take(&mut self.updates.phase);
        let Phase::Installing(offer) = phase else {
            self.updates.phase = phase;
            return;
        };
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
            self.modals.dialog(Dialog::Error(text));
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
    use super::*;
    use crate::scratch::Scratch;

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    /// A tray starting up with its file of the version announced in `dir`.
    fn start(dir: &Path) -> Updates {
        Updates::new(Some(dir.join(ANNOUNCED_FILE)))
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
    fn without_a_file_an_update_is_still_announced_once_per_run() {
        let mut updates = Updates::new(None);
        assert!(updates.announce(version("9.0.0")));
        assert!(!updates.announce(version("9.0.0")));

        // A file that cannot be written (a folder in its place) is no different.
        let dir = Scratch::new("announced-unwritable");
        fs::create_dir(dir.0.join(ANNOUNCED_FILE)).unwrap();
        let mut updates = start(&dir.0);
        assert!(updates.announce(version("9.0.0")));
        assert!(!updates.announce(version("9.0.0")));
    }

    /// Runs a check that ends with `result`, as its worker thread reports it.
    fn check(updates: &mut Updates, result: anyhow::Result<Option<&str>>) -> Checked {
        updates.checking();
        updates.checked(result.map(|found| found.map(|v| Offer::of(version(v)))), true).unwrap()
    }

    /// What the menu offers to install, and its activity line.
    fn offered(updates: &Updates) -> (Option<String>, Option<String>) {
        let view = updates.view(true);
        (view.available.map(|v| v.to_string()), view.activity)
    }

    #[test]
    fn a_failed_check_keeps_offering_a_known_update() {
        let mut updates = Updates::new(None);
        assert!(matches!(check(&mut updates, Ok(Some("9.0.0"))), Checked::Available { new: true, .. }));
        updates.checking();
        assert_eq!(offered(&updates), (None, Some("Checking for updates…".into())));

        let failed = updates.checked(Err(anyhow::anyhow!("no network")), true);
        assert!(matches!(failed, Some(Checked::Failed(_))), "{failed:?}");
        // The failure leaves no trace in the menu, and the update is still there to install.
        assert_eq!(offered(&updates), (Some("9.0.0".into()), None));
        assert!(matches!(&updates.phase, Phase::Available(offer) if offer.version() == version("9.0.0")));

        let again = check(&mut updates, Ok(Some("9.0.0")));
        assert!(matches!(again, Checked::Available { new: false, .. }), "{again:?}");
    }

    #[test]
    fn a_check_due_during_sleep_waits_for_the_network_after_waking() {
        let mut updates = Updates::new(None);
        let woke = updates.next_check + Duration::from_mins(5);
        updates.resumed(woke);
        assert_eq!(updates.next_check, woke + FIRST_CHECK);

        // One not due yet keeps its time.
        let later = woke + CHECK_INTERVAL;
        updates.next_check = later;
        updates.resumed(woke);
        assert_eq!(updates.next_check, later);
    }

    #[test]
    fn a_failed_check_without_a_known_update_offers_nothing() {
        let mut updates = Updates::new(None);
        assert!(matches!(check(&mut updates, Err(anyhow::anyhow!("rate limited"))), Checked::Failed(_)));
        assert_eq!(offered(&updates), (None, None));
    }

    #[test]
    fn nothing_is_checked_automatically_while_the_settings_file_does_not_load() {
        // At startup, a file that does not load leaves the defaults in effect, which check.
        let defaults = Config::default();
        assert!(!checks_automatically(&defaults, false, &LinkStatus::Connected), "it may say not to");
        assert!(checks_automatically(&defaults, true, &LinkStatus::Connected));
        let opted_out = Config { check_for_updates: false, ..Config::default() };
        assert!(!checks_automatically(&opted_out, true, &LinkStatus::Connected));
        assert!(!checks_automatically(&defaults, true, &LinkStatus::NotInstalled), "nothing to update");
    }

    #[test]
    fn a_check_that_finds_nothing_newer_withdraws_a_known_update() {
        let mut updates = Updates::new(None);
        check(&mut updates, Ok(Some("9.0.0")));
        assert!(matches!(check(&mut updates, Ok(None)), Checked::Latest));
        assert_eq!(offered(&updates), (None, None));
    }

    #[test]
    fn a_click_on_an_offer_while_a_recheck_runs_installs_it() {
        let mut updates = Updates::new(None);
        check(&mut updates, Ok(Some("9.0.0")));
        // The open menu offers 9.0.0, and an automatic recheck starts before the click.
        updates.checking();
        let chosen = updates.chosen(version("9.0.0"));
        assert_eq!(chosen.as_ref().map(Offer::version), Some(version("9.0.0")));
        assert!(updates.chosen(version("8.9.9")).is_none(), "a click from an older menu");

        // What `install_update` does with it. The recheck that ends meanwhile changes nothing.
        updates.phase = Phase::Downloading(version("9.0.0"));
        assert!(updates.checked(Ok(Some(Offer::of(version("9.0.1")))), true).is_none());
        assert_eq!(offered(&updates), (None, Some("Downloading autogamma 9.0.0…".into())));
        assert_eq!(updates.announced, Some(version("9.0.0")));
    }

    #[test]
    fn a_click_installs_only_the_release_it_offered() {
        let mut app = super::super::tests::app(None);
        check(&mut app.updates, Ok(Some("9.0.1")));
        // The menu opened on 9.0.0, and a check found 9.0.1 before the click.
        app.install_update(version("9.0.0"));
        assert!(matches!(&app.updates.phase, Phase::Available(offer) if offer.version() == version("9.0.1")));
        assert_eq!(offered(&app.updates), (Some("9.0.1".into()), None));
        // Likewise while a recheck runs.
        app.updates.checking();
        app.install_update(version("9.0.0"));
        assert!(
            matches!(&app.updates.phase, Phase::Checking(Some(offer)) if offer.version() == version("9.0.1"))
        );
    }

    #[test]
    fn a_helper_that_ends_while_no_update_installs_keeps_the_offer() {
        let mut app = super::super::tests::app(None);
        check(&mut app.updates, Ok(Some("9.0.0")));
        app.on_update_installed(&HelperOutcome::Declined);
        assert_eq!(offered(&app.updates), (Some("9.0.0".into()), None));
    }

    #[test]
    fn a_check_that_ends_after_checks_are_turned_off_is_not_announced() {
        let mut app = super::super::tests::app(None);
        app.updates.checking();
        app.update_config(|c| c.check_for_updates = false);
        app.on_checked(false, Ok(Some(Offer::of(version("9.0.0")))));
        assert_eq!(app.updates.announced, None);

        // A check the user asks for still says what it found.
        app.updates.checking();
        app.on_checked(true, Ok(Some(Offer::of(version("9.0.0")))));
        assert_eq!(app.updates.announced, Some(version("9.0.0")));
        assert!(matches!(app.modals.next(), Some(super::super::Modal::Dialog(Dialog::Ask { .. }))));
    }
}
