//! autogamma's release tooling, run as `cargo xtask <command>`.
//!
//! - `keygen --secret-key <file>`: creates the release signing key once. Prints the public key to
//!   compile into `autogamma_release::RELEASE_PUBLIC_KEY`; the secret file becomes the
//!   `AUTOGAMMA_RELEASE_KEY` Actions secret and an offline backup, and nothing else.
//! - `sign-release --dir <dist> [--tag vX.Y.Z]`: writes and signs the manifest for the binaries in
//!   `<dist>`, then verifies the result exactly as an installed autogamma would.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use autogamma_release::{
    MANIFEST_NAME, Manifest, OPTIONAL_FILES, RELEASE_PUBLIC_KEY, REQUIRED_FILES, SIGNATURE_NAME, Version,
};
use clap::{Parser, Subcommand};

/// The environment variable `sign-release` reads the secret key from unless `--secret-key` is given.
const KEY_ENV: &str = "AUTOGAMMA_RELEASE_KEY";
const UNTRUSTED_COMMENT: &str = "autogamma release signature";

#[derive(Parser, Debug)]
#[command(name = "cargo xtask", about = "autogamma release tooling")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create the release signing key (once).
    Keygen {
        /// Where to write the secret key. Must not exist yet.
        #[arg(long)]
        secret_key: PathBuf,
    },
    /// Write and sign the release manifest for the binaries in a directory.
    SignRelease {
        /// Directory holding the release binaries; the manifest and signature are written next to them.
        #[arg(long)]
        dir: PathBuf,
        /// The git tag being released; must be `v` followed by the workspace version.
        #[arg(long)]
        tag: Option<String>,
        /// Read the secret key from this file instead of the `AUTOGAMMA_RELEASE_KEY` variable.
        #[arg(long)]
        secret_key: Option<PathBuf>,
    },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Keygen { secret_key } => keygen(&secret_key),
        Command::SignRelease { dir, tag, secret_key } => {
            sign_release(&dir, tag.as_deref(), secret_key.as_deref())
        }
    }
}

fn keygen(path: &Path) -> anyhow::Result<()> {
    let pair = minisign::KeyPair::generate_unencrypted_keypair()?;
    let secret = pair.sk.to_box(Some("autogamma release signing key"))?.into_string();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
    file.write_all(secret.as_bytes())?;
    println!("secret key written to {}", path.display());
    println!("public key: {}", pair.pk.to_base64());
    Ok(())
}

fn sign_release(dir: &Path, tag: Option<&str>, secret_key: Option<&Path>) -> anyhow::Result<()> {
    let version: Version = env!("CARGO_PKG_VERSION").parse()?;
    if let Some(tag) = tag {
        ensure!(tag == format!("v{version}"), "tag {tag} does not match the workspace version {version}");
    }

    let secret = match secret_key {
        Some(path) => fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
        // An Actions secret that was never added arrives as an empty variable.
        None => std::env::var(KEY_ENV)
            .ok()
            .filter(|key| !key.trim().is_empty())
            .with_context(|| format!("{KEY_ENV} is not set"))?,
    };
    let secret = minisign::SecretKeyBox::from_string(secret.trim())?.into_unencrypted_secret_key()?;
    let public = minisign::PublicKey::from_secret_key(&secret)?;
    if public.to_base64() != RELEASE_PUBLIC_KEY {
        bail!("this secret key does not match RELEASE_PUBLIC_KEY; installed copies would reject the release");
    }

    let mut files = Vec::new();
    for &name in REQUIRED_FILES.iter().chain(OPTIONAL_FILES) {
        let path = dir.join(name);
        match fs::read(&path) {
            Ok(bytes) => files.push((name, bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && OPTIONAL_FILES.contains(&name) => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    let manifest = Manifest::describe(version, files.iter().map(|(n, b)| (*n, b.as_slice()))).to_toml();
    let trusted_comment = format!("autogamma {version}");
    let signature = minisign::sign(
        Some(&public),
        &secret,
        manifest.as_bytes(),
        Some(&trusted_comment),
        Some(UNTRUSTED_COMMENT),
    )?
    .into_string();

    // Check the published pair exactly as the updater will before anything is uploaded.
    let verified = Manifest::verify(
        manifest.as_bytes(),
        &signature,
        RELEASE_PUBLIC_KEY,
        REQUIRED_FILES,
        OPTIONAL_FILES,
    )?;
    for (name, bytes) in &files {
        verified.check_file(name, bytes)?;
    }

    fs::write(dir.join(MANIFEST_NAME), &manifest)?;
    fs::write(dir.join(SIGNATURE_NAME), &signature)?;
    println!("signed autogamma {version}:");
    for file in &verified.files {
        println!("  {:<18} {:>9} bytes  sha256 {}", file.name, file.size, file.sha256);
    }
    Ok(())
}
