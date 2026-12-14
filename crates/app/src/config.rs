//! User settings: `%APPDATA%\autogamma\config.toml`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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

    /// Displays autogamma manages: HDR on, not excluded, and one per GDI source (clones share a ramp).
    #[must_use]
    pub fn managed_ids(&self, displays: &[Display]) -> Vec<DisplayId> {
        let mut sources: Vec<&str> = Vec::new();
        displays
            .iter()
            .filter(|d| d.hdr && !self.excludes(d))
            .filter(|d| {
                let first = !sources.contains(&d.gdi_name.as_str());
                sources.push(&d.gdi_name);
                first
            })
            .map(|d| d.id.clone())
            .collect()
    }
}

/// A config file and the modification time it was last read or written at.
#[derive(Debug)]
pub struct ConfigFile {
    path: PathBuf,
    seen: Option<SystemTime>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path} is not valid: {source}")]
    Parse { path: PathBuf, source: Box<toml::de::Error> },
    #[error("writing {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
}

impl ConfigFile {
    /// The per-user file, `%APPDATA%\autogamma\config.toml`.
    pub fn user() -> io::Result<Self> {
        Ok(Self::at(known_folder(&FOLDERID_RoamingAppData)?.join(APP_DIR).join("config.toml")))
    }

    #[must_use]
    pub const fn at(path: PathBuf) -> Self {
        Self { path, seen: None }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the file; a missing file is the default config.
    pub fn load(&mut self) -> Result<Config, ConfigError> {
        self.seen = modified(&self.path);
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(source) => return Err(ConfigError::Read { path: self.path.clone(), source }),
        };
        toml::from_str(&text).map_err(|e| ConfigError::Parse { path: self.path.clone(), source: Box::new(e) })
    }

    /// Writes atomically (see [`write_atomically`]), so a crash never leaves a truncated config.
    pub fn save(&mut self, config: &Config) -> Result<(), ConfigError> {
        let write_err = |source| ConfigError::Write { path: self.path.clone(), source };
        let text = toml::to_string_pretty(config).map_err(|e| write_err(io::Error::other(e)))?;
        let text = format!("# autogamma settings. Edited by the tray menu; comments are not kept.\n{text}");
        write_atomically(&self.path, &text).map_err(write_err)?;
        self.seen = modified(&self.path);
        Ok(())
    }

    /// Whether the file changed on disk since it was last loaded or saved.
    #[must_use]
    pub fn changed_on_disk(&self) -> bool {
        modified(&self.path) != self.seen
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Replaces `path` with `text` through a temporary file beside it and a rename, so the file is always
/// either the old text or the new, never half written. Creates the folder if needed.
pub(crate) fn write_atomically(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_added_extension("tmp");
    fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, path))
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
    use autogamma_core::policy::Correction;

    use super::*;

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

    #[test]
    fn partial_files_fill_in_defaults_and_typos_are_rejected() {
        let config: Config = toml::from_str("[policy.apps]\n\"game.exe\" = \"off\"\n").unwrap();
        assert_eq!(config.gamma, Gamma::G22);
        assert!(config.check_for_updates, "update checks default on");
        assert_eq!(config.policy.app_override("GAME.EXE"), Some(Correction::Off));
        assert!(toml::from_str::<Config>("gama = \"2.4\"").is_err());
        assert!(toml::from_str::<Config>("gamma = \"2.3\"").is_err());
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
}
