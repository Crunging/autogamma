//! autogamma's entry in Settings > Apps > Installed apps: what Windows shows for it, and the command its
//! Uninstall button runs.

use std::io;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    RegDeleteKeyW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::HSTRING;

use crate::win::{from_wide, wide};

/// Where Windows looks for the apps installed for every user. One key, so installing again never
/// lists autogamma twice.
const KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\autogamma";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Value {
    Text(String),
    Number(u32),
}

/// The entry for autogamma `version` installed in `dir`, whose files take `size` bytes. It names no
/// publisher: the executables' version information names none.
pub(super) fn values(dir: &Path, version: &str, size: u64) -> Vec<(&'static str, Value)> {
    let exe = dir.join("autogamma.exe").display().to_string();
    vec![
        ("DisplayName", Value::Text("autogamma".into())),
        ("DisplayVersion", Value::Text(version.into())),
        ("DisplayIcon", Value::Text(format!("{exe},0"))),
        ("InstallLocation", Value::Text(dir.display().to_string())),
        // Run without administrator rights: it asks for them itself.
        ("UninstallString", Value::Text(format!("\"{exe}\" uninstall"))),
        // The same without a word on failure, which only the exit code then reports. Success is silent
        // either way.
        ("QuietUninstallString", Value::Text(format!("\"{exe}\" uninstall --quiet"))),
        ("EstimatedSize", Value::Number(u32::try_from(size.div_ceil(1024)).unwrap_or(u32::MAX))),
        // No Modify or Repair button: there is nothing to choose, and the tray's menu repairs.
        ("NoModify", Value::Number(1)),
        ("NoRepair", Value::Number(1)),
    ]
}

/// Where the entry's values are kept: the registry, or a map in tests.
pub(super) trait Store {
    fn get(&self, name: &str) -> Option<Value>;
    fn set(&mut self, name: &str, value: &Value) -> io::Result<()>;
    /// Removes the whole entry. Having none is no error.
    fn remove(&mut self) -> io::Result<()>;
}

/// Makes the entry hold `values`, writing only those that differ. Windows shows when the entry last
/// changed as the date the app was installed, so writing what is already there would move that date to
/// every start of the service.
pub(super) fn sync(store: &mut impl Store, values: &[(&str, Value)]) -> io::Result<()> {
    for (name, value) in values {
        if store.get(name).as_ref() != Some(value) {
            store.set(name, value)?;
        }
    }
    Ok(())
}

/// The entry in the registry.
pub(super) struct Registry {
    root: HKEY,
    key: HSTRING,
}

impl Registry {
    /// autogamma's entry among the apps installed for every user. Changing it needs administrator
    /// rights.
    pub(super) fn installed_apps() -> Self {
        Self { root: HKEY_LOCAL_MACHINE, key: HSTRING::from(KEY) }
    }
}

impl Store for Registry {
    fn get(&self, name: &str) -> Option<Value> {
        let name = HSTRING::from(name);
        let mut kind = REG_VALUE_TYPE::default();
        // Ample for a path under Program Files; a longer value reads as different and is written again.
        let mut data = [0u16; 1024];
        let mut size = u32::try_from(size_of_val(&data)).unwrap_or(u32::MAX);
        // SAFETY: `data` is `size` bytes long, and `kind` and `size` are valid out pointers. REG_SZ data
        // comes back NUL-terminated.
        let status = unsafe {
            RegGetValueW(
                self.root,
                &self.key,
                &name,
                RRF_RT_REG_SZ | RRF_RT_REG_DWORD,
                Some(&raw mut kind),
                Some(data.as_mut_ptr().cast()),
                Some(&raw mut size),
            )
        };
        match (status == ERROR_SUCCESS).then_some(kind)? {
            REG_SZ => Some(Value::Text(from_wide(&data))),
            REG_DWORD => Some(Value::Number(u32::from(data[0]) | u32::from(data[1]) << 16)),
            _ => None,
        }
    }

    fn set(&mut self, name: &str, value: &Value) -> io::Result<()> {
        let (kind, data): (REG_VALUE_TYPE, Vec<u8>) = match value {
            Value::Text(text) => (REG_SZ, wide(text).iter().flat_map(|unit| unit.to_le_bytes()).collect()),
            Value::Number(number) => (REG_DWORD, number.to_le_bytes().to_vec()),
        };
        let size = u32::try_from(data.len()).map_err(io::Error::other)?;
        // SAFETY: `data` is `size` bytes of data of type `kind`, REG_SZ's with its NUL. The key is
        // created if it does not exist yet.
        let status = unsafe {
            RegSetKeyValueW(
                self.root,
                &self.key,
                &HSTRING::from(name),
                kind.0,
                Some(data.as_ptr().cast()),
                size,
            )
        };
        status.ok().map_err(io::Error::from)
    }

    fn remove(&mut self) -> io::Result<()> {
        // SAFETY: a valid key name. The key has values but no subkeys, which this deletes with it.
        let status = unsafe { RegDeleteKeyW(self.root, &self.key) };
        if status == ERROR_FILE_NOT_FOUND { Ok(()) } else { status.ok().map_err(io::Error::from) }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    use super::*;

    const DIR: &str = r"C:\Program Files\autogamma";

    /// The entry kept in memory, with the names of the values written, in order.
    #[derive(Debug, Default)]
    pub(in crate::install) struct Fake {
        pub(in crate::install) values: std::collections::BTreeMap<String, Value>,
        pub(in crate::install) written: Vec<String>,
    }

    impl Store for Fake {
        fn get(&self, name: &str) -> Option<Value> {
            self.values.get(name).cloned()
        }

        fn set(&mut self, name: &str, value: &Value) -> io::Result<()> {
            self.written.push(name.to_owned());
            self.values.insert(name.to_owned(), value.clone());
            Ok(())
        }

        fn remove(&mut self) -> io::Result<()> {
            self.values.clear();
            Ok(())
        }
    }

    /// A key of this user's own that is gone again when the test ends, to put the registry calls
    /// themselves through. The real entry is machine-wide and takes administrator rights.
    struct Scratch(Registry);

    impl Scratch {
        fn new() -> Self {
            let key = format!(r"Software\autogamma-test-{}", std::process::id());
            Self(Registry { root: HKEY_CURRENT_USER, key: HSTRING::from(key) })
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = self.0.remove();
        }
    }

    #[test]
    fn the_registry_holds_what_is_written_and_nothing_once_the_entry_is_removed() {
        let mut entry = Scratch::new();
        entry.0.remove().expect("having no entry is no error");
        assert_eq!(entry.0.get("DisplayName"), None);

        let values = values(Path::new(DIR), "1.2.3", 3 * 1024 * 1024);
        sync(&mut entry.0, &values).unwrap();
        for (name, value) in &values {
            assert_eq!(entry.0.get(name).as_ref(), Some(value), "{name}");
        }
        // A newer version changes what differs and leaves the rest readable.
        sync(&mut entry.0, &super::values(Path::new(DIR), "1.3.0", 3 * 1024 * 1024)).unwrap();
        assert_eq!(entry.0.get("DisplayVersion"), Some(Value::Text("1.3.0".into())));
        assert_eq!(entry.0.get("NoModify"), Some(Value::Number(1)));

        entry.0.remove().unwrap();
        assert_eq!(entry.0.get("DisplayName"), None);
        assert_eq!(entry.0.get("NoModify"), None);
    }

    fn text(fake: &Fake, name: &str) -> String {
        match fake.values.get(name) {
            Some(Value::Text(text)) => text.clone(),
            other => panic!("{name}: {other:?}"),
        }
    }

    fn number(fake: &Fake, name: &str) -> u32 {
        match fake.values.get(name) {
            Some(Value::Number(number)) => *number,
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn the_entry_says_what_windows_shows_and_how_to_uninstall() {
        let mut entry = Fake::default();
        sync(&mut entry, &values(Path::new(DIR), "1.2.3", 3 * 1024 * 1024 + 1)).unwrap();
        assert_eq!(text(&entry, "DisplayName"), "autogamma");
        assert_eq!(text(&entry, "DisplayVersion"), "1.2.3");
        assert_eq!(text(&entry, "DisplayIcon"), r"C:\Program Files\autogamma\autogamma.exe,0");
        assert_eq!(text(&entry, "InstallLocation"), DIR);
        // Quoted: the path has a space in it.
        assert_eq!(
            text(&entry, "UninstallString"),
            r#""C:\Program Files\autogamma\autogamma.exe" uninstall"#
        );
        assert_eq!(
            text(&entry, "QuietUninstallString"),
            r#""C:\Program Files\autogamma\autogamma.exe" uninstall --quiet"#
        );
        assert_eq!(number(&entry, "EstimatedSize"), 3 * 1024 + 1, "in KiB, rounded up");
        assert_eq!(number(&entry, "NoModify"), 1);
        assert_eq!(number(&entry, "NoRepair"), 1);
        assert!(!entry.values.contains_key("Publisher"), "the version information names none");
    }

    #[test]
    fn an_update_changes_only_what_differs_and_a_restart_changes_nothing() {
        let mut entry = Fake::default();
        sync(&mut entry, &values(Path::new(DIR), "1.2.3", 4096)).unwrap();
        assert_eq!(entry.written.len(), 9, "a first listing writes the whole entry");

        entry.written.clear();
        sync(&mut entry, &values(Path::new(DIR), "1.2.3", 4096)).unwrap();
        assert!(entry.written.is_empty(), "the service started again: {:?}", entry.written);

        sync(&mut entry, &values(Path::new(DIR), "1.3.0", 4096)).unwrap();
        assert_eq!(entry.written, ["DisplayVersion"]);
        assert_eq!(text(&entry, "DisplayVersion"), "1.3.0");
    }
}
