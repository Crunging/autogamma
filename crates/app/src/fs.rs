//! Replacing a file whole, and moving one into place while another program holds it for a moment.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::time::Duration;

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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::scratch::{Scratch, hold};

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
        let started = Instant::now();
        assert!(write_atomically(&path, "paused = true\n").is_err());
        // Soon: the tray's window waits on it.
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        drop(held);
        assert_eq!(fs::read_to_string(&path).unwrap(), "gamma = \"2.4\"\n");
        let left: Vec<_> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["config.toml"]);
    }
}
