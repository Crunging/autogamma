//! What the tray remembers between runs that is not a setting: `%LOCALAPPDATA%\autogamma\state.toml`.
//!
//! Settings are the user's, in `config.toml`; this file is the tray's own and never needs editing. It
//! is TOML through the same parser as the settings, so someone who comes across it can read it, and a
//! later field joins under `#[serde(default)]` without a new format. Keys this build does not know are
//! ignored, so a newer version's file still reads after going back to an older one.
//!
//! All of it is best effort: a missing, unreadable or malformed file is an empty state and a failed
//! write is the caller's to log. The worst outcome is a notification shown a second time.

use std::fs;
use std::io;
use std::path::PathBuf;

use autogamma_release::Version;
use serde::{Deserialize, Serialize};
use windows::Win32::UI::Shell::FOLDERID_LocalAppData;

use crate::config::{APP_DIR, write_atomically};
use crate::win::known_folder;

/// The file's first line, for whoever opens it.
const HEADER: &str = "# What autogamma remembers between runs; safe to delete. \
                      Settings are in %APPDATA%\\autogamma\\config.toml.\n";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct TrayState {
    /// The newest release a notification has announced.
    pub(super) announced_update: Option<Version>,
}

#[derive(Debug)]
pub(super) struct StateFile {
    path: PathBuf,
}

impl StateFile {
    /// The per-user file, `%LOCALAPPDATA%\autogamma\state.toml`. Local, not roaming: what one
    /// machine's tray has said means nothing to another's.
    pub(super) fn user() -> io::Result<Self> {
        Ok(Self::at(known_folder(&FOLDERID_LocalAppData)?.join(APP_DIR).join("state.toml")))
    }

    pub(super) const fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// What earlier runs remembered; empty when there is nothing readable.
    pub(super) fn load(&self) -> TrayState {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return TrayState::default(),
            Err(e) => {
                tracing::warn!("reading {}: {e}; starting without it", self.path.display());
                return TrayState::default();
            }
        };
        toml::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!("{} is not valid, starting without it: {e}", self.path.display());
            TrayState::default()
        })
    }

    pub(super) fn save(&self, state: &TrayState) -> io::Result<()> {
        let text = toml::to_string(state).map_err(io::Error::other)?;
        write_atomically(&self.path, &format!("{HEADER}{text}"))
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
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn announced(version: &str) -> TrayState {
        TrayState { announced_update: Some(version.parse().unwrap()) }
    }

    #[test]
    fn remembers_across_runs() {
        let dir = Scratch::new("state-round-trip");
        // In a folder that does not exist yet, as on a first run.
        let file = StateFile::at(dir.0.join("autogamma").join("state.toml"));
        assert_eq!(file.load(), TrayState::default());
        file.save(&announced("9.1.2")).unwrap();
        assert_eq!(StateFile::at(file.path.clone()).load(), announced("9.1.2"));
        let text = fs::read_to_string(&file.path).unwrap();
        assert!(text.starts_with(HEADER) && text.contains("announced_update = \"9.1.2\""), "{text}");
    }

    #[test]
    fn anything_unreadable_is_an_empty_state() {
        let dir = Scratch::new("state-unreadable");
        let path = dir.0.join("state.toml");
        let unreadable: [&[u8]; 4] =
            [b"announced_update = \"soon\"", b"announced_update = ", b"[[", b"\xff\xfe\x00junk"];
        for bytes in unreadable {
            fs::write(&path, bytes).unwrap();
            assert_eq!(StateFile::at(path.clone()).load(), TrayState::default(), "{bytes:?}");
        }
        // A folder where the file belongs can be neither read nor replaced; both only report it.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let file = StateFile::at(path);
        assert_eq!(file.load(), TrayState::default());
        assert!(file.save(&announced("9.0.0")).is_err());
    }

    #[test]
    fn keys_from_another_version_are_ignored() {
        let dir = Scratch::new("state-other-version");
        let path = dir.0.join("state.toml");
        fs::write(&path, "announced_update = \"9.0.0\"\nsomething_later = [1, 2]\n").unwrap();
        assert_eq!(StateFile::at(path).load(), announced("9.0.0"));
    }
}
