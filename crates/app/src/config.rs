//! User settings: `%APPDATA%\autogamma\config.toml`.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use autogamma_core::policy::Policy;
use autogamma_display::{Display, DisplayId, GammaTarget};
use serde::{Deserialize, Serialize};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_RoamingAppData};

use crate::protected_dir::{self, ADMINISTRATORS_AND_SYSTEM};
use crate::win::known_folder;

pub const APP_DIR: &str = "autogamma";

/// The SDR transfer function the correction targets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gamma {
    #[default]
    #[serde(rename = "2.2")]
    G22,
    #[serde(rename = "2.4")]
    G24,
}

impl From<Gamma> for GammaTarget {
    fn from(g: Gamma) -> Self {
        match g {
            Gamma::G22 => Self::Gamma22,
            Gamma::G24 => Self::Gamma24,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `"2.2"` (most SDR content) or `"2.4"` (dark-room video mastering).
    pub gamma: Gamma,
    /// Stop correcting entirely (every display back to identity) until resumed.
    pub paused: bool,
    /// Look for a new signed release once a day.
    pub check_for_updates: bool,
    /// Displays never touched, by device path or friendly name.
    pub exclude_displays: Vec<String>,
    pub policy: Policy,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gamma: Gamma::default(),
            paused: false,
            check_for_updates: true,
            exclude_displays: Vec::new(),
            policy: Policy::default(),
        }
    }
}

impl Config {
    #[must_use]
    pub fn excludes(&self, display: &Display) -> bool {
        self.exclude_displays.iter().any(|e| {
            e.eq_ignore_ascii_case(display.id.as_str()) || e.eq_ignore_ascii_case(&display.friendly_name)
        })
    }

    /// Displays autogamma manages: HDR on, not excluded, and one per GDI source, the first (the one
    /// windows on it are found on). Clones share a source, and with it a ramp: a source is managed
    /// only if every display on it is HDR and none is excluded.
    #[must_use]
    pub fn managed_ids(&self, displays: &[Display]) -> Vec<DisplayId> {
        let mut managed: Vec<DisplayId> = Vec::new();
        for (index, display) in displays.iter().enumerate() {
            let same_source = |other: &&Display| other.gdi_name == display.gdi_name;
            let first = !displays[..index].iter().any(|other| same_source(&other));
            if first
                && displays.iter().filter(same_source).all(|d| d.hdr && !self.excludes(d))
                && !managed.contains(&display.id)
            {
                managed.push(display.id.clone());
            }
        }
        managed
    }
}

/// A config file, the modification time it was last read or written at, and whether the last load
/// failed.
#[derive(Debug)]
pub struct ConfigFile {
    path: PathBuf,
    seen: Option<SystemTime>,
    /// The last load failed, so the settings in effect are a fallback, not the file's. Nothing is
    /// saved over the file until a load succeeds: it would replace settings nobody has loaded.
    failed: bool,
    /// The last load could not read the file at all (another program held it open, say). It is
    /// read again at the next check, whatever its modification time.
    unread: bool,
    /// The modification time at the last [`settled_change`](Self::settled_change) or load.
    polled: Option<SystemTime>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    /// `line`: where the error is, counting from 1, when the parser can tell.
    #[error("{path} is not valid: {source}")]
    Parse { path: PathBuf, line: Option<usize>, source: Box<toml::de::Error> },
    #[error("writing {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    /// The file loads now, but the last load of it failed, so saving would put a fallback in place
    /// of settings nobody has loaded. The next load picks them up.
    #[error("{path} has not been loaded since it failed to load")]
    NotLoaded { path: PathBuf },
}

impl ConfigError {
    /// What is wrong, in a few words for the tray's status line.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Read { .. } => "Settings file cannot be read".to_owned(),
            Self::Parse { line: Some(line), .. } => format!("Settings file has an error on line {line}"),
            Self::Parse { line: None, .. } => "Settings file has an error".to_owned(),
            Self::Write { .. } => "Settings file cannot be saved".to_owned(),
            Self::NotLoaded { .. } => "Settings file not loaded yet".to_owned(),
        }
    }

    /// What the parser or the system said about it, without the path: the detail that goes under
    /// [`summary`](Self::summary) in a notification.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Read { source, .. } | Self::Write { source, .. } => source.to_string(),
            Self::Parse { source, .. } => source.message().to_owned(),
            Self::NotLoaded { .. } => "it has not been loaded since it failed to load".to_owned(),
        }
    }

    /// Whether `other` reports the same problem: the file saved again with the mistake still in it.
    #[must_use]
    pub fn same_as(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }

    /// Whether the file could not be read at all, which may last only a moment: another program
    /// (antivirus, a backup, an editor) held it open. A file that was read but is not UTF-8 holds a
    /// mistake, as one that does not parse does.
    fn unread(&self) -> bool {
        matches!(self, Self::Read { source, .. } if source.kind() != io::ErrorKind::InvalidData)
    }
}

impl ConfigFile {
    /// The per-user file, `%APPDATA%\autogamma\config.toml`.
    pub fn user() -> io::Result<Self> {
        Ok(Self::at(known_folder(&FOLDERID_RoamingAppData)?.join(APP_DIR).join("config.toml")))
    }

    #[must_use]
    pub const fn at(path: PathBuf) -> Self {
        Self { path, seen: None, failed: false, unread: false, polled: None }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the last [`load`](Self::load) succeeded, so the settings in effect started from the
    /// file's, not from a fallback.
    #[must_use]
    pub const fn loaded(&self) -> bool {
        !self.failed
    }

    /// Reads the file; a missing file is the default config.
    pub fn load(&mut self) -> Result<Config, ConfigError> {
        self.seen = modified(&self.path);
        self.polled = self.seen;
        let read = self.read();
        self.failed = read.is_err();
        self.unread = read.as_ref().is_err_and(ConfigError::unread);
        Ok(read?.unwrap_or_default())
    }

    /// Writes atomically (see [`write_atomically`]), so a crash never leaves a truncated config.
    ///
    /// Writes nothing while the file there does not load, and fails with the error loading it gives:
    /// it holds the user's settings, typo and all, and every one of them comes back once they fix it.
    /// Checked on every save, since the file can break after it was last loaded. Nor while the last
    /// [`load`](Self::load) failed, even if the file loads now ([`ConfigError::NotLoaded`]): `config`
    /// then started from a fallback, and would replace settings nobody has loaded.
    pub fn save(&mut self, config: &Config) -> Result<(), ConfigError> {
        self.read()?;
        if self.failed {
            return Err(ConfigError::NotLoaded { path: self.path.clone() });
        }
        let write_err = |source| ConfigError::Write { path: self.path.clone(), source };
        let text = toml::to_string_pretty(config).map_err(|e| write_err(io::Error::other(e)))?;
        let text = format!("# autogamma settings. Edited by the tray menu; comments are not kept.\n{text}");
        write_atomically(&self.path, &text).map_err(write_err)?;
        self.seen = modified(&self.path);
        Ok(())
    }

    /// Whether the file may hold settings not loaded yet: it changed on disk since it was last
    /// loaded or saved, or the last load could not read it at all. A file that did not load
    /// because of a mistake in it is not read again until it changes.
    #[must_use]
    pub fn changed_on_disk(&self) -> bool {
        self.unread || modified(&self.path) != self.seen
    }

    /// For a check that comes round regularly: [`changed_on_disk`](Self::changed_on_disk), and
    /// with the same modification time as at the check before (or the load). A program saving the
    /// file may empty it first and write it a moment later, and what is there in between is not
    /// what was saved.
    pub fn settled_change(&mut self) -> bool {
        let now = modified(&self.path);
        let before = std::mem::replace(&mut self.polled, now);
        now == before && (self.unread || now != self.seen)
    }

    /// The settings in the file; `None` if there is no file.
    fn read(&self) -> Result<Option<Config>, ConfigError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(ConfigError::Read { path: self.path.clone(), source }),
        };
        toml::from_str(&text).map(Some).map_err(|e| {
            let line = e.span().map(|span| 1 + text.bytes().take(span.start).filter(|&b| b == b'\n').count());
            ConfigError::Parse { path: self.path.clone(), line, source: Box::new(e) }
        })
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Replaces `path` with `text` through a temporary file beside it, on disk before a rename puts it in
/// place, so the file is always either the old text or the new, never half written, even after a power
/// cut. The rename waits out a program that holds the file for a moment, but only briefly, as this runs
/// on the tray's window thread, and a write that fails leaves no temporary file behind. Creates the
/// folder if needed.
pub(crate) fn write_atomically(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_added_extension("tmp");
    let written = fs::File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| rename_retrying(&tmp, path, 1));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Renames, retrying for about two seconds: antivirus often holds a freshly written executable open
/// while it scans it.
pub(crate) fn rename_patiently(from: &Path, to: &Path) -> io::Result<()> {
    rename_retrying(from, to, 10)
}

/// Renames, retrying up to `retries` times, 200 ms apart.
fn rename_retrying(from: &Path, to: &Path, mut retries: u32) -> io::Result<()> {
    loop {
        match fs::rename(from, to) {
            Err(e) if retries > 0 => {
                tracing::debug!("moving {} into place: {e}; retrying", from.display());
                retries -= 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

/// Where the tray writes its logs: `%LOCALAPPDATA%\autogamma\logs`.
pub fn user_log_dir() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join(APP_DIR).join("logs"))
}

/// The service's log folder, below `%ProgramData%`.
const SERVICE_LOG_LEVELS: &[&str] = &[APP_DIR, "logs"];

/// Where the service and the elevated setup helper write their logs: `%ProgramData%\autogamma\logs`.
/// For reading; they write through [`secure_service_log_dir`].
pub fn service_log_dir() -> io::Result<PathBuf> {
    let mut path = known_folder(&FOLDERID_ProgramData)?;
    path.extend(SERVICE_LOG_LEVELS);
    Ok(path)
}

/// [`service_log_dir`], made or checked so that only SYSTEM and Administrators can change anything in it
/// (see [`protected_dir`]). An error means nothing may be written there.
pub fn secure_service_log_dir() -> anyhow::Result<PathBuf> {
    let program_data = known_folder(&FOLDERID_ProgramData)?;
    Ok(protected_dir::prepare(&program_data, SERVICE_LOG_LEVELS, ADMINISTRATORS_AND_SYSTEM)?)
}

#[cfg(test)]
mod tests {
    use autogamma_core::PresentationMode;
    use autogamma_core::policy::Correction;

    use super::*;
    use crate::scratch::Scratch;

    fn display(id: &str, source: u8, hdr: bool) -> Display {
        Display {
            id: DisplayId(format!(r"\\?\DISPLAY#{id}")),
            gdi_name: format!(r"\\.\DISPLAY{source}"),
            friendly_name: id.to_owned(),
            hmonitor: isize::from(source),
            rect: autogamma_display::Rect::default(),
            hdr,
            sdr_white_nits: 203.0,
        }
    }

    fn managed(config: &Config, displays: &[Display]) -> Vec<String> {
        config
            .managed_ids(displays)
            .iter()
            .map(|id| id.as_str().trim_start_matches(r"\\?\DISPLAY#").to_owned())
            .collect()
    }

    #[test]
    fn hdr_displays_are_managed_unless_excluded() {
        let displays = [display("A", 1, true), display("B", 2, false), display("C", 3, true)];
        assert_eq!(managed(&Config::default(), &displays), ["A", "C"]);
        let config = Config { exclude_displays: vec!["c".into()], ..Config::default() };
        assert_eq!(managed(&config, &displays), ["A"]);
    }

    #[test]
    fn a_source_cloned_to_several_displays_is_managed_once_and_only_if_all_of_them_may_be() {
        // Clones share one ramp, and windows on them are found on the first.
        let both_hdr = [display("A", 1, true), display("B", 1, true)];
        assert_eq!(managed(&Config::default(), &both_hdr), ["A"]);
        // A correction there would reach the SDR clone too, whichever comes first.
        let mixed = [display("A", 1, false), display("B", 1, true), display("C", 2, true)];
        assert_eq!(managed(&Config::default(), &mixed), ["C"]);
        let mixed = [display("A", 1, true), display("B", 1, false)];
        assert_eq!(managed(&Config::default(), &mixed), Vec::<String>::new());
        // And the excluded one.
        let config = Config { exclude_displays: vec!["B".into()], ..Config::default() };
        assert_eq!(managed(&config, &both_hdr), Vec::<String>::new());
        // A display listed twice counts once.
        let twice = [display("A", 1, true), display("A", 2, true)];
        assert_eq!(managed(&Config::default(), &twice), ["A"]);
    }

    #[test]
    fn round_trips_through_toml() {
        let mut config = Config { gamma: Gamma::G24, paused: true, ..Config::default() };
        config.exclude_displays.push("DELL U2720Q".into());
        config.policy.auto_hdr = Correction::Off;
        config.policy.set_app_override("Wow.exe", Some(Correction::Off));
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(text.contains("gamma = \"2.4\""), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    /// The settings file as v0.2.2 saved it with its defaults: no `wide_color`, and `browser_hdr` on.
    const V0_2_2: &str = "# autogamma settings. Edited by the tray menu; comments are not kept.\n\
        gamma = \"2.2\"\npaused = false\ncheck_for_updates = true\nexclude_displays = []\n\n\
        [policy]\nauto_hdr = \"on\"\nbrowser_hdr = \"on\"\n\n[policy.apps]\n";

    #[test]
    fn files_saved_by_v0_2_2_load_and_their_browser_hdr_is_ignored() {
        for value in ["on", "off"] {
            let dir = Scratch::new(&format!("config-v0.2.2-{value}"));
            let path = dir.0.join("config.toml");
            fs::write(&path, V0_2_2.replace("browser_hdr = \"on\"", &format!("browser_hdr = \"{value}\"")))
                .unwrap();
            let config = ConfigFile::at(path).load().unwrap();
            assert_eq!(config, Config::default(), "browser_hdr = {value}");
            assert_eq!(config.policy.wide_color, Correction::On);
            let browser_page = config.policy.decide(PresentationMode::BrowserHdr, Some("brave.exe"));
            assert_eq!(browser_page.correction, Correction::Off, "browser_hdr = {value}");
        }
    }

    #[test]
    fn browser_hdr_is_never_saved() {
        let dir = Scratch::new("config-browser-hdr");
        let path = dir.0.join("config.toml");
        fs::write(&path, V0_2_2).unwrap();
        let mut file = ConfigFile::at(path.clone());
        let config = file.load().unwrap();
        file.save(&config).unwrap();
        // Otherwise the same file, so v0.2.2, which fills in a missing `browser_hdr`, still loads it.
        assert_eq!(fs::read_to_string(&path).unwrap(), V0_2_2.replace("browser_hdr = \"on\"\n", ""));
    }

    #[test]
    fn wide_color_is_written_only_when_off() {
        // Left out when on, so a file the tray saves still loads in versions that predate the field.
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!text.contains("wide_color"), "{text}");
        let config: Config = toml::from_str("[policy]\nwide_color = \"off\"\n").unwrap();
        assert_eq!(config.policy.wide_color, Correction::Off);
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(text.contains("wide_color = \"off\""), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn partial_files_fill_in_defaults_and_typos_are_rejected() {
        let config: Config = toml::from_str("[policy.apps]\n\"game.exe\" = \"off\"\n").unwrap();
        assert_eq!(config.gamma, Gamma::G22);
        assert!(config.check_for_updates, "update checks default on");
        assert_eq!(config.policy.app_override("GAME.EXE"), Some(Correction::Off));
        assert!(toml::from_str::<Config>("gama = \"2.4\"").is_err());
        assert!(toml::from_str::<Config>("gamma = \"2.3\"").is_err());
        let error = toml::from_str::<Config>("[policy]\nbrowser_hrd = \"on\"\n").unwrap_err();
        assert!(error.message().contains("unknown field `browser_hrd`"), "{error}");
    }

    /// Opens `path` the way a program that shares it with nobody does (antivirus, a backup), so
    /// reading it fails until the returned handle is dropped. Its timestamp still reads.
    fn hold(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt as _;
        fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
    }

    /// The user's settings: nothing like the defaults.
    fn customized() -> Config {
        let mut config = Config {
            paused: true,
            check_for_updates: false,
            exclude_displays: vec!["Projector".into()],
            ..Config::default()
        };
        config.policy.set_app_override("game.exe", Some(Correction::Off));
        config
    }

    #[test]
    fn a_file_that_could_not_be_read_is_read_again_at_the_next_check() {
        let dir = Scratch::new("config-held");
        let path = dir.0.join("config.toml");
        ConfigFile::at(path.clone()).save(&customized()).unwrap();
        let held = hold(&path);
        let mut file = ConfigFile::at(path);
        let error = file.load().unwrap_err();
        assert!(matches!(error, ConfigError::Read { .. }), "{error}");
        assert!(file.changed_on_disk(), "read again although its time is the same");
        assert!(file.settled_change(), "at the heartbeat's next poll");

        // Still held at the next check: the same error, so the tray does not tell anyone again.
        assert!(file.load().unwrap_err().same_as(&error));
        drop(held);
        assert!(file.changed_on_disk());
        assert_eq!(file.load().unwrap(), customized());
        assert!(!file.changed_on_disk());
    }

    #[test]
    fn a_setting_changed_after_a_failed_read_keeps_the_others() {
        // As the tray does it: start while another program holds the file, run on the defaults,
        // then change one setting from the menu after the file is free again.
        let dir = Scratch::new("config-held-edit");
        let path = dir.0.join("config.toml");
        ConfigFile::at(path.clone()).save(&customized()).unwrap();
        let held = hold(&path);
        let mut file = ConfigFile::at(path.clone());
        let mut active = file.load().unwrap_or_default();
        drop(held);
        if file.changed_on_disk() {
            active = file.load().unwrap();
        }
        active.gamma = Gamma::G24;
        file.save(&active).unwrap();
        assert_eq!(ConfigFile::at(path).load().unwrap(), Config { gamma: Gamma::G24, ..customized() });
    }

    #[test]
    fn a_fallback_is_never_saved_over_a_file_that_did_not_load() {
        // Held when loaded, free when saved, with no load in between.
        let dir = Scratch::new("config-held-save");
        let path = dir.0.join("config.toml");
        ConfigFile::at(path.clone()).save(&customized()).unwrap();
        let held = hold(&path);
        let mut file = ConfigFile::at(path.clone());
        assert!(file.load().is_err());
        assert!(matches!(file.save(&paused_defaults()), Err(ConfigError::Read { .. })), "still held");
        drop(held);
        let refused = file.save(&paused_defaults()).unwrap_err();
        assert!(matches!(refused, ConfigError::NotLoaded { .. }), "{refused}");
        assert_eq!(ConfigFile::at(path.clone()).load().unwrap(), customized());

        // Likewise a file fixed between a load that failed on its typo and the save.
        fs::write(&path, TYPO).unwrap();
        assert!(file.load().is_err());
        fs::write(&path, TYPO.replace("\"of\"", "\"off\"")).unwrap();
        assert!(matches!(file.save(&paused_defaults()), Err(ConfigError::NotLoaded { .. })));
        assert_eq!(fs::read_to_string(&path).unwrap(), TYPO.replace("\"of\"", "\"off\""));
        assert!(file.load().is_ok());
        file.save(&paused_defaults()).unwrap();
    }

    #[test]
    fn save_then_load_and_change_detection() {
        let dir = std::env::temp_dir().join(format!("autogamma-test-{}", std::process::id()));
        let mut file = ConfigFile::at(dir.join("config.toml"));
        assert_eq!(file.load().unwrap(), Config::default(), "missing file is the default");
        let config = Config { paused: true, ..Config::default() };
        file.save(&config).unwrap();
        assert!(!file.changed_on_disk());
        assert_eq!(ConfigFile::at(file.path().to_owned()).load().unwrap(), config);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Writes `text` to `path` as if `secs` seconds after 1970, so that each write is a change
    /// whatever the clock's resolution.
    fn write_at(path: &Path, text: &str, secs: u64) {
        fs::write(path, text).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    #[test]
    fn a_change_is_loaded_once_its_time_is_the_same_at_two_checks() {
        let dir = Scratch::new("config-settled");
        let path = dir.0.join("config.toml");
        write_at(&path, "gamma = \"2.4\"\n", 1);
        let mut file = ConfigFile::at(path.clone());
        file.load().unwrap();
        assert!(!file.settled_change(), "nothing changed");

        // An editor empties the file, and a check comes before it writes the settings.
        write_at(&path, "", 2);
        assert!(!file.settled_change(), "changed since the check before");
        write_at(&path, "paused = true\n", 3);
        assert!(!file.settled_change(), "and changed again");
        assert!(file.settled_change(), "the same as at the check before: saved");
        assert_eq!(file.load().unwrap(), paused_defaults());
        assert!(!file.settled_change(), "loaded");

        // A file that goes missing is a change too, once it stays missing.
        fs::remove_file(&path).unwrap();
        assert!(!file.settled_change());
        assert!(file.settled_change());
    }

    /// Per-app choices with a typo in the last one.
    const TYPO: &str = "gamma = \"2.4\"\n\n[policy.apps]\n\"game.exe\" = \"off\"\n\"video.exe\" = \"of\"\n";

    /// What the tray falls back to and saves from its menu.
    fn paused_defaults() -> Config {
        Config { paused: true, ..Config::default() }
    }

    #[test]
    fn a_file_that_does_not_parse_is_never_replaced() {
        let dir = Scratch::new("config-typo");
        let path = dir.0.join("config.toml");
        fs::write(&path, TYPO).unwrap();
        let mut file = ConfigFile::at(path.clone());
        let error = file.load().unwrap_err();
        assert!(matches!(error, ConfigError::Parse { line: Some(5), .. }), "{error}");
        assert_eq!(error.summary(), "Settings file has an error on line 5");

        let refused = file.save(&paused_defaults()).unwrap_err();
        assert!(matches!(refused, ConfigError::Parse { line: Some(5), .. }), "{refused}");
        assert_eq!(fs::read_to_string(&path).unwrap(), TYPO);
    }

    #[test]
    fn an_error_names_its_cause_and_is_told_apart_from_another() {
        let dir = Scratch::new("config-error-detail");
        let path = dir.0.join("config.toml");
        fs::write(&path, TYPO).unwrap();
        let mut file = ConfigFile::at(path.clone());
        let error = file.load().unwrap_err();
        let reason = error.reason();
        assert!(
            reason.contains("`of`") && !reason.contains("config.toml") && !reason.contains('\n'),
            "{reason}"
        );

        // Saved again as it is, the mistake is the same one; a different mistake is not.
        assert!(file.load().unwrap_err().same_as(&error));
        fs::write(&path, TYPO.replace("\"2.4\"", "2.4")).unwrap();
        let other = file.load().unwrap_err();
        assert!(matches!(other, ConfigError::Parse { line: Some(1), .. }), "{other}");
        assert!(!other.same_as(&error));
    }

    #[test]
    fn a_file_that_breaks_after_loading_is_not_replaced_either() {
        let dir = Scratch::new("config-breaks");
        let path = dir.0.join("config.toml");
        let mut file = ConfigFile::at(path.clone());
        file.save(&Config::default()).unwrap();
        assert_eq!(file.load().unwrap(), Config::default());

        // Edited while the tray runs, and a menu change arrives before the reload has looked.
        fs::write(&path, TYPO).unwrap();
        assert!(matches!(file.save(&paused_defaults()), Err(ConfigError::Parse { .. })));
        assert_eq!(fs::read_to_string(&path).unwrap(), TYPO);
    }

    #[test]
    fn a_file_that_is_not_utf8_is_not_replaced() {
        let dir = Scratch::new("config-utf16");
        let path = dir.0.join("config.toml");
        // As Notepad writes it with "UTF-16 LE" chosen.
        let utf16: Vec<u8> = "\u{feff}paused = true\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        fs::write(&path, &utf16).unwrap();
        let mut file = ConfigFile::at(path.clone());
        let error = file.load().unwrap_err();
        assert_eq!(error.summary(), "Settings file cannot be read", "{error}");
        assert!(!file.changed_on_disk(), "a mistake in it, not read again until it changes");
        assert!(matches!(file.save(&paused_defaults()), Err(ConfigError::Read { .. })));
        assert_eq!(fs::read(&path).unwrap(), utf16);
    }

    #[test]
    fn fixing_the_file_is_picked_up_and_saving_works_again() {
        let dir = Scratch::new("config-fixed");
        let path = dir.0.join("config.toml");
        fs::write(&path, TYPO).unwrap();
        // Long ago, so the fix below is a change whatever the clock's resolution.
        fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let mut file = ConfigFile::at(path.clone());
        assert!(file.load().is_err());
        assert!(!file.loaded());
        assert!(!file.changed_on_disk());

        fs::write(&path, TYPO.replace("\"of\"", "\"off\"")).unwrap();
        assert!(file.changed_on_disk());
        let mut config = file.load().unwrap();
        assert!(file.loaded());
        assert_eq!(
            (config.gamma, config.policy.app_override("video.exe")),
            (Gamma::G24, Some(Correction::Off))
        );
        config.paused = true;
        file.save(&config).unwrap();
        assert_eq!(ConfigFile::at(path).load().unwrap(), config);
    }

    #[test]
    fn a_save_waits_out_a_program_that_holds_the_file_for_a_moment() {
        let dir = Scratch::new("config-save-held");
        let path = dir.0.join("config.toml");
        fs::write(&path, "gamma = \"2.4\"\n").unwrap();
        // An antivirus scan or a backup, done a moment later.
        let held = hold(&path);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        write_atomically(&path, "paused = true\n").unwrap();
        release.join().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "paused = true\n");
        assert!(!path.with_added_extension("tmp").exists());
    }

    #[test]
    fn a_save_that_fails_leaves_the_file_and_nothing_beside_it() {
        let dir = Scratch::new("config-save-failed");
        let path = dir.0.join("config.toml");
        fs::write(&path, "gamma = \"2.4\"\n").unwrap();
        let held = hold(&path);
        let started = std::time::Instant::now();
        assert!(write_atomically(&path, "paused = true\n").is_err());
        // Soon: the tray's window waits on it.
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        drop(held);
        assert_eq!(fs::read_to_string(&path).unwrap(), "gamma = \"2.4\"\n");
        let left: Vec<_> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["config.toml"]);
    }
}
