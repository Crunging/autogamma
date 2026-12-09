//! autogamma's signed release manifest: what the release tooling publishes and the updater trusts.
//!
//! A release carries its binaries plus [`MANIFEST_NAME`], which lists each binary's size and SHA-256,
//! and [`SIGNATURE_NAME`], a minisign (Ed25519) signature of the manifest's exact bytes by the release
//! key. The updater checks the signature against [`RELEASE_PUBLIC_KEY`], compiled into every build,
//! and then each file against the manifest, so neither GitHub nor the network is trusted for integrity.
//! The manifest holds no URLs or paths: file names come from a fixed allowlist the caller supplies.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Digest as _;

/// The public half of the release signing key (minisign format).
pub const RELEASE_PUBLIC_KEY: &str = "RWRhTACh+YAaPu2AkAbzmpsSkTTb5m1M9BCxUmi3H1bvXIku5NjFi/IL";

/// Files every release ships, and the updater installs.
pub const REQUIRED_FILES: &[&str] = &["autogamma.exe"];
/// Files a release may ship besides those.
pub const OPTIONAL_FILES: &[&str] = &["autogamma-cli.exe"];

/// The manifest's asset name in a release.
pub const MANIFEST_NAME: &str = "autogamma-release.toml";
/// The manifest signature's asset name in a release.
pub const SIGNATURE_NAME: &str = "autogamma-release.toml.minisig";
/// Largest manifest or signature accepted.
pub const MAX_MANIFEST_SIZE: u64 = 64 << 10;
/// Largest file a manifest may list.
pub const MAX_FILE_SIZE: u64 = 64 << 20;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the release public key is malformed: {0}")]
    PublicKey(minisign_verify::Error),
    #[error("the release signature is malformed: {0}")]
    SignatureFormat(minisign_verify::Error),
    #[error("the release manifest is not signed by the autogamma release key: {0}")]
    Signature(minisign_verify::Error),
    #[error("the release manifest is malformed: {0}")]
    Manifest(String),
    #[error("{0:?} is not a valid version (expected MAJOR.MINOR.PATCH)")]
    Version(String),
    #[error("the release manifest lists {0:?}, which is not an autogamma file")]
    UnexpectedFile(String),
    #[error("the release manifest lists {0:?} twice")]
    DuplicateFile(String),
    #[error("the release manifest does not list {0:?}")]
    MissingFile(String),
    #[error("the release manifest lists {name} at {size} bytes, over the {MAX_FILE_SIZE}-byte limit")]
    TooLarge { name: String, size: u64 },
    #[error("{name} is {actual} bytes, but the release manifest says {expected}")]
    Size { name: String, expected: u64, actual: u64 },
    #[error("{0} does not match the SHA-256 in the release manifest")]
    Digest(String),
}

/// A release version: `MAJOR.MINOR.PATCH`, compared numerically.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl FromStr for Version {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let invalid = || Error::Version(s.to_owned());
        // Digits only: `u32::from_str` alone would accept a leading `+`.
        let number = |part: &str| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            part.parse::<u32>().map_err(|_| invalid())
        };
        let mut parts = s.split('.');
        let (Some(major), Some(minor), Some(patch), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        Ok(Self { major: number(major)?, minor: number(minor)?, patch: number(patch)? })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// A SHA-256 digest, written as 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256(pub [u8; 32]);

impl Sha256 {
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha2::Sha256::digest(bytes).into())
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256({self})")
    }
}

impl FromStr for Sha256 {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err(format!("{s:?} is not a lowercase hex SHA-256")),
        };
        if s.len() != 64 {
            return Err(format!("{s:?} is not a lowercase hex SHA-256"));
        }
        let mut out = [0u8; 32];
        let (pairs, _) = s.as_bytes().as_chunks::<2>();
        for (byte, &[high, low]) in out.iter_mut().zip(pairs) {
            *byte = (digit(high)? << 4) | digit(low)?;
        }
        Ok(Self(out))
    }
}

impl Serialize for Sha256 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Sha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub sha256: Sha256,
}

/// What a release contains. Only trust one returned by [`Manifest::verify`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: Version,
    pub files: Vec<FileEntry>,
}

impl Manifest {
    /// Describes `files` (name, contents) as release `version`.
    #[must_use]
    pub fn describe<'a>(version: Version, files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Self {
        let files = files
            .into_iter()
            .map(|(name, bytes)| FileEntry {
                name: name.to_owned(),
                size: bytes.len() as u64,
                sha256: Sha256::of(bytes),
            })
            .collect();
        Self { version, files }
    }

    /// The manifest as published: the exact bytes that get signed.
    #[must_use]
    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).expect("a manifest always serializes")
    }

    /// Checks that `signature` is the release key's signature of `manifest`, then parses it and checks
    /// that it lists exactly `required` plus any of `optional`, each once.
    pub fn verify(
        manifest: &[u8],
        signature: &str,
        public_key: &str,
        required: &[&str],
        optional: &[&str],
    ) -> Result<Self, Error> {
        let key = minisign_verify::PublicKey::from_base64(public_key).map_err(Error::PublicKey)?;
        let signature = minisign_verify::Signature::decode(signature).map_err(Error::SignatureFormat)?;
        // Legacy (non-prehashed) signatures are refused: minisign has made prehashed ones since 0.8.
        key.verify(manifest, &signature, false).map_err(Error::Signature)?;

        let text = std::str::from_utf8(manifest).map_err(|e| Error::Manifest(e.to_string()))?;
        let parsed: Self = toml::from_str(text).map_err(|e| Error::Manifest(e.message().to_owned()))?;
        parsed.check_names(required, optional)?;
        Ok(parsed)
    }

    fn check_names(&self, required: &[&str], optional: &[&str]) -> Result<(), Error> {
        for (i, file) in self.files.iter().enumerate() {
            if !required.iter().chain(optional).any(|n| *n == file.name) {
                return Err(Error::UnexpectedFile(file.name.clone()));
            }
            if self.files[..i].iter().any(|f| f.name == file.name) {
                return Err(Error::DuplicateFile(file.name.clone()));
            }
            if file.size > MAX_FILE_SIZE {
                return Err(Error::TooLarge { name: file.name.clone(), size: file.size });
            }
        }
        match required.iter().find(|n| !self.files.iter().any(|f| f.name == **n)) {
            Some(missing) => Err(Error::MissingFile((*missing).to_owned())),
            None => Ok(()),
        }
    }

    /// The entry for `name`, if listed.
    #[must_use]
    pub fn file(&self, name: &str) -> Option<&FileEntry> {
        self.files.iter().find(|f| f.name == name)
    }

    /// Checks downloaded `bytes` against the entry for `name`.
    pub fn check_file(&self, name: &str, bytes: &[u8]) -> Result<(), Error> {
        let entry = self.file(name).ok_or_else(|| Error::UnexpectedFile(name.to_owned()))?;
        let actual = bytes.len() as u64;
        if actual != entry.size {
            return Err(Error::Size { name: name.to_owned(), expected: entry.size, actual });
        }
        if Sha256::of(bytes) != entry.sha256 {
            return Err(Error::Digest(name.to_owned()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: &[&str] = &["app.exe"];
    const OPTIONAL: &[&str] = &["cli.exe"];

    struct Signer {
        public: String,
        secret: minisign::SecretKey,
    }

    impl Signer {
        fn new() -> Self {
            let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
            Self { public: pair.pk.to_base64(), secret: pair.sk }
        }

        fn sign(&self, bytes: &[u8]) -> String {
            minisign::sign(None, &self.secret, bytes, Some("test"), None).unwrap().into_string()
        }
    }

    fn manifest() -> Manifest {
        let version = "1.2.3".parse().unwrap();
        Manifest::describe(version, [("app.exe", &b"app"[..]), ("cli.exe", &b"cli"[..])])
    }

    #[test]
    fn versions_are_strict_and_numeric() {
        let v = |s: &str| s.parse::<Version>();
        assert_eq!(v("0.10.2").unwrap(), Version { major: 0, minor: 10, patch: 2 });
        assert!(v("0.10.2").unwrap() > v("0.9.99").unwrap());
        for bad in ["", "1", "1.2", "1.2.3.4", "1.2.x", "+1.2.3", "1..3", "v1.2.3", "1.2.3-beta", " 1.2.3"] {
            assert!(v(bad).is_err(), "{bad:?}");
        }
        assert_eq!(v("12.0.7").unwrap().to_string(), "12.0.7");
    }

    #[test]
    fn digests_round_trip_as_lowercase_hex() {
        let d = Sha256::of(b"abc");
        assert_eq!(d.to_string(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(d.to_string().parse::<Sha256>().unwrap(), d);
        assert!(d.to_string().to_uppercase().parse::<Sha256>().is_err());
        assert!("abc".parse::<Sha256>().is_err());
    }

    #[test]
    fn a_signed_manifest_verifies_and_checks_files() {
        let signer = Signer::new();
        let text = manifest().to_toml();
        let verified = Manifest::verify(
            text.as_bytes(),
            &signer.sign(text.as_bytes()),
            &signer.public,
            REQUIRED,
            OPTIONAL,
        )
        .unwrap();
        assert_eq!(verified, manifest());
        verified.check_file("app.exe", b"app").unwrap();
        assert!(matches!(verified.check_file("app.exe", b"apq"), Err(Error::Digest(_))));
        assert!(matches!(verified.check_file("app.exe", b"apps"), Err(Error::Size { .. })));
        assert!(matches!(verified.check_file("evil.exe", b"app"), Err(Error::UnexpectedFile(_))));
    }

    #[test]
    fn tampering_or_another_key_is_rejected() {
        let signer = Signer::new();
        let text = manifest().to_toml();
        let signature = signer.sign(text.as_bytes());
        let tampered = text.replace("1.2.3", "9.2.3");
        assert!(matches!(
            Manifest::verify(tampered.as_bytes(), &signature, &signer.public, REQUIRED, OPTIONAL),
            Err(Error::Signature(_))
        ));
        let other = Signer::new();
        assert!(Manifest::verify(text.as_bytes(), &signature, &other.public, REQUIRED, OPTIONAL).is_err());
        assert!(matches!(
            Manifest::verify(text.as_bytes(), "garbage", &signer.public, REQUIRED, OPTIONAL),
            Err(Error::SignatureFormat(_))
        ));
    }

    #[test]
    fn only_allowlisted_files_once_each() {
        let signer = Signer::new();
        let check = |m: &Manifest| {
            let text = m.to_toml();
            Manifest::verify(
                text.as_bytes(),
                &signer.sign(text.as_bytes()),
                &signer.public,
                REQUIRED,
                OPTIONAL,
            )
        };
        let v = "1.0.0".parse().unwrap();
        let unexpected = Manifest::describe(v, [("app.exe", &b"a"[..]), (r"..\evil.dll", &b"x"[..])]);
        assert!(matches!(check(&unexpected), Err(Error::UnexpectedFile(_))));
        let twice = Manifest::describe(v, [("app.exe", &b"a"[..]), ("app.exe", &b"b"[..])]);
        assert!(matches!(check(&twice), Err(Error::DuplicateFile(_))));
        let missing = Manifest::describe(v, [("cli.exe", &b"c"[..])]);
        assert!(matches!(check(&missing), Err(Error::MissingFile(_))));
        assert!(check(&Manifest::describe(v, [("app.exe", &b"a"[..])])).is_ok(), "optional may be absent");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let signer = Signer::new();
        let text = format!("{}\nurl = \"https://example.com\"\n", manifest().to_toml());
        let result = Manifest::verify(
            text.as_bytes(),
            &signer.sign(text.as_bytes()),
            &signer.public,
            REQUIRED,
            OPTIONAL,
        );
        assert!(matches!(result, Err(Error::Manifest(_))));
    }

    #[test]
    fn the_release_key_parses() {
        assert!(minisign_verify::PublicKey::from_base64(RELEASE_PUBLIC_KEY).is_ok());
    }
}
