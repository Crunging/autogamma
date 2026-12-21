//! Updating from signed GitHub releases.
//!
//! The tray checks [`RELEASES_URL`] for a newer signed manifest ([`check`]), downloads the release
//! into a per-user staging folder ([`download`]), then runs the installed copy elevated as
//! `autogamma.exe update <folder>` ([`install_staged`]). That helper trusts nothing in the
//! user-writable folder: it verifies the manifest's signature with the key compiled into it, checks
//! every file against the manifest, and installs exactly the bytes it checked.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use autogamma_release::{
    MANIFEST_NAME, MAX_MANIFEST_SIZE, Manifest, RELEASE_PUBLIC_KEY, SIGNATURE_NAME, Version,
};
use windows::Win32::UI::Shell::FOLDERID_LocalAppData;

use crate::config::APP_DIR;
use crate::http::{self, HttpError};
use crate::install::{self, BINARIES, Payload};
use crate::win::known_folder;

/// Where releases are published.
pub const RELEASES_URL: &str = "https://github.com/Crunging/autogamma/releases";

/// This build's version.
pub(crate) fn current_version() -> Version {
    crate::VERSION.parse().expect("the crate version is MAJOR.MINOR.PATCH")
}

/// A release newer than this build, whose manifest verified against the release key.
#[derive(Clone, Debug)]
pub struct Offer {
    pub manifest: Manifest,
    manifest_bytes: Vec<u8>,
    signature: String,
}

impl Offer {
    #[must_use]
    pub const fn version(&self) -> Version {
        self.manifest.version
    }

    /// The release's page on GitHub, with its notes.
    #[must_use]
    pub fn notes_url(&self) -> String {
        format!("{RELEASES_URL}/tag/v{}", self.version())
    }

    /// An offer of `version` without files, for tests of what the tray does with one.
    #[cfg(test)]
    pub(crate) fn of(version: Version) -> Self {
        Self {
            manifest: Manifest::describe(version, []),
            manifest_bytes: Vec::new(),
            signature: String::new(),
        }
    }
}

/// Fetches the latest release's signed manifest. `Some` if it is newer than this build; `None` if
/// not, or if nothing has been released yet.
pub fn check() -> anyhow::Result<Option<Offer>> {
    let latest = format!("{RELEASES_URL}/latest/download");
    let manifest_bytes = match http::get(&format!("{latest}/{MANIFEST_NAME}"), MAX_MANIFEST_SIZE) {
        Ok(bytes) => bytes,
        Err(HttpError::Status(404)) => return Ok(None),
        Err(e) => return Err(e).context("downloading the release manifest"),
    };
    let signature = http::get(&format!("{latest}/{SIGNATURE_NAME}"), MAX_MANIFEST_SIZE)
        .context("downloading the release signature")?;
    let signature = String::from_utf8(signature).context("the release signature is not text")?;
    let manifest = Manifest::verify(&manifest_bytes, &signature, RELEASE_PUBLIC_KEY)?;
    Ok((manifest.version > current_version()).then_some(Offer { manifest, manifest_bytes, signature }))
}

/// Downloads `offer`'s files into its staging folder, checking each against the manifest, and returns
/// the folder.
pub fn download(offer: &Offer) -> anyhow::Result<PathBuf> {
    let dir = staging_root()?.join(offer.version().to_string());
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    for file in &offer.manifest.files {
        // Names are allowlisted by `Manifest::verify`, so they are plain file names.
        let url = format!("{RELEASES_URL}/download/v{}/{}", offer.version(), file.name);
        let bytes = http::get(&url, file.size).with_context(|| format!("downloading {}", file.name))?;
        offer.manifest.check_file(&file.name, &bytes)?;
        std::fs::write(dir.join(&file.name), &bytes)?;
    }
    std::fs::write(dir.join(MANIFEST_NAME), &offer.manifest_bytes)?;
    std::fs::write(dir.join(SIGNATURE_NAME), &offer.signature)?;
    Ok(dir)
}

/// The elevated half: installs the release staged in `dir` over the current installation and returns
/// the installed tray executable.
pub fn install_staged(dir: &Path) -> anyhow::Result<PathBuf> {
    let lock = install::SetupLock::take()?;
    // Looked at under the lock: the installation may have been updated since this copy started, or
    // since its tray offered the release.
    let installed = baseline(install::installed_version(&install::install_dir()?), current_version())?;
    let (version, payload) = load_staged(dir, RELEASE_PUBLIC_KEY, installed)?;
    tracing::info!(from = %installed, to = %version, "installing update");
    install::deploy(Some(&payload), &lock)
}

/// What a staged release must be newer than: the version `installed` now, or with nothing installed,
/// the version `running` this helper. An installed copy whose version cannot be read is not updated
/// over, which might go back a version: that is for a deliberate repair (`install`).
fn baseline(installed: io::Result<Option<Version>>, running: Version) -> anyhow::Result<Version> {
    let installed = installed.context("the installed autogamma's version cannot be read")?;
    Ok(installed.unwrap_or(running))
}

/// Reads and checks a staged release. `dir` is writable by the unelevated user, so nothing in it is
/// trusted: the manifest must carry a valid signature, the release must be newer than `installed`,
/// and each file must match the manifest. The bytes checked are the bytes returned.
fn load_staged(dir: &Path, public_key: &str, installed: Version) -> anyhow::Result<(Version, Payload)> {
    let manifest_bytes = read_capped(&dir.join(MANIFEST_NAME), MAX_MANIFEST_SIZE)?;
    let signature = String::from_utf8(read_capped(&dir.join(SIGNATURE_NAME), MAX_MANIFEST_SIZE)?)
        .context("the release signature is not text")?;
    let manifest = Manifest::verify(&manifest_bytes, &signature, public_key)?;
    ensure!(
        manifest.version > installed,
        "autogamma {} is not newer than the installed {installed}",
        manifest.version
    );
    let mut payload = Payload::default();
    for &name in BINARIES {
        let Some(entry) = manifest.file(name) else { continue };
        let bytes = read_capped(&dir.join(name), entry.size)?;
        manifest.check_file(name, &bytes)?;
        payload.add(name, bytes);
    }
    Ok((manifest.version, payload))
}

/// Removes staged releases this build has caught up with. Best effort.
pub fn clean_staging() {
    let Ok(entries) = staging_root().and_then(std::fs::read_dir) else { return };
    let current = current_version();
    for entry in entries.flatten() {
        let stale =
            entry.file_name().to_str().and_then(|n| n.parse::<Version>().ok()).is_some_and(|v| v <= current);
        if stale && let Err(e) = std::fs::remove_dir_all(entry.path()) {
            tracing::debug!("removing {}: {e}", entry.path().display());
        }
    }
}

/// `%LOCALAPPDATA%\autogamma\updates`.
fn staging_root() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join(APP_DIR).join("updates"))
}

/// Reads `path`, refusing anything longer than `limit` bytes.
fn read_capped(path: &Path, limit: u64) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    ensure!(bytes.len() as u64 <= limit, "{} is larger than expected", path.display());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;

    #[test]
    fn this_build_has_a_release_version() {
        assert_eq!(current_version().to_string(), crate::VERSION);
    }

    /// Stages a release signed with a fresh key, as [`download`] would, and returns that public key.
    fn stage(dir: &Path, version: &str, files: &[(&str, &[u8])]) -> String {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let manifest = Manifest::describe(version.parse().unwrap(), files.iter().copied()).to_toml();
        let signature = minisign::sign(None, &pair.sk, manifest.as_bytes(), Some("test"), None).unwrap();
        std::fs::write(dir.join(MANIFEST_NAME), &manifest).unwrap();
        std::fs::write(dir.join(SIGNATURE_NAME), signature.into_string()).unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        pair.pk.to_base64()
    }

    const RELEASE: &[(&str, &[u8])] = &[("autogamma.exe", b"tray"), ("autogamma-cli.exe", b"cli")];

    #[test]
    fn a_staged_release_loads_exactly_what_was_signed() {
        let dir = Scratch::new("staged-ok");
        let key = stage(&dir.0, "0.3.0", RELEASE);
        let (version, payload) = load_staged(&dir.0, &key, "0.2.0".parse().unwrap()).unwrap();
        assert_eq!(version.to_string(), "0.3.0");
        assert_eq!(payload.files().collect::<Vec<_>>(), RELEASE);
    }

    #[test]
    fn a_staged_release_is_refused_if_anything_is_off() {
        let installed = "0.2.0".parse().unwrap();

        let dir = Scratch::new("staged-tampered");
        let key = stage(&dir.0, "0.3.0", RELEASE);
        std::fs::write(dir.0.join("autogamma.exe"), b"evil").unwrap();
        assert!(load_staged(&dir.0, &key, installed).is_err(), "a file swapped after download");

        let dir = Scratch::new("staged-other-key");
        stage(&dir.0, "0.3.0", RELEASE);
        let stranger = minisign::KeyPair::generate_unencrypted_keypair().unwrap().pk.to_base64();
        assert!(load_staged(&dir.0, &stranger, installed).is_err(), "signed by another key");

        let dir = Scratch::new("staged-old");
        let key = stage(&dir.0, "0.2.0", RELEASE);
        assert!(load_staged(&dir.0, &key, installed).is_err(), "not newer");

        let dir = Scratch::new("staged-missing");
        let key = stage(&dir.0, "0.3.0", RELEASE);
        std::fs::remove_file(dir.0.join("autogamma-cli.exe")).unwrap();
        assert!(load_staged(&dir.0, &key, installed).is_err(), "a listed file is missing");
    }

    #[test]
    fn a_staged_release_must_be_newer_than_what_is_installed_now() {
        let (running, staged, installed) = ("0.3.0".parse().unwrap(), "0.4.0", "0.5.0".parse().unwrap());
        let dir = Scratch::new("staged-behind");
        let key = stage(&dir.0, staged, RELEASE);
        // The tray offered 0.4.0 to its own 0.3.0, but 0.5.0 was installed meanwhile.
        let installed = baseline(Ok(Some(installed)), running).unwrap();
        assert!(load_staged(&dir.0, &key, installed).is_err(), "would go back a version");
        // Nothing installed: newer than this helper is enough.
        assert!(load_staged(&dir.0, &key, baseline(Ok(None), running).unwrap()).is_ok());
        // An installed version that cannot be read is not guessed at.
        let unreadable = baseline(Err(io::Error::from(io::ErrorKind::InvalidData)), running).unwrap_err();
        assert!(format!("{unreadable:#}").contains("cannot be read"), "{unreadable:#}");
    }

    #[test]
    fn read_capped_refuses_oversized_files() {
        let dir = Scratch::new("capped");
        let path = dir.0.join("file");
        std::fs::write(&path, b"12345").unwrap();
        assert_eq!(read_capped(&path, 5).unwrap(), b"12345");
        assert!(read_capped(&path, 4).is_err());
    }

    #[test]
    #[ignore = "network: checks the published releases"]
    fn checks_the_published_release() {
        let offer = check().unwrap();
        println!("{:?}", offer.map(|o| o.version()));
    }
}
