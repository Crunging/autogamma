//! Folders that SYSTEM and the elevated setup helper write in, out of standard users' reach.
//!
//! Every user may create folders and files in `%ProgramData%`, and a folder made there inherits that.
//! So a user could create `%ProgramData%\autogamma` before the first install, or leave a junction, a
//! link or a file named like tomorrow's log in a folder an older version made, and have SYSTEM write
//! wherever that leads. [`prepare`] walks down to the folder one level at a time. It holds each level by
//! a handle opened without following reparse points, and before anything is written there:
//!
//! - It refuses a level that is a reparse point (a junction or symbolic link), not a folder, or owned by
//!   anyone but the trusted owners. An owner can always give themselves access again, and may still
//!   hold handles opened before the folder's ACL changed, so such a folder cannot be repaired.
//! - It gives each level a protected DACL through the handle it checked: SYSTEM and Administrators full
//!   control, Users read, inherited by everything made inside. Only the folder's own DACL is set:
//!   nothing already inside is trusted, so nothing inside is touched.
//! - It starts the innermost folder, the only one written in, over empty unless it already carried that
//!   DACL. One made under the inherited ACL may hold whatever a user planted there under a predictable
//!   name, and the user may still hold a handle to it that lets them add more after its DACL changes.
//!   It is deleted, removing links rather than following them, and made again.
//!
//! A level that passes cannot be renamed or replaced by a standard user, who has no delete access to it
//! and no delete-child access to its parent. So the path keeps naming the folders that were checked,
//! and callers write through it.

use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SetKernelObjectSecurity,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
};
use windows::core::{HSTRING, Owned, PWSTR};

use crate::win::{SecurityDescriptor, size_u32};

/// Who may own the service's folders: Administrators, which owns the folders made (an elevated
/// administrator and SYSTEM may both assign it), and SYSTEM.
pub const ADMINISTRATORS_AND_SYSTEM: &[&str] = &["S-1-5-32-544", "S-1-5-18"];

/// Users may read and traverse (`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`), so the unelevated tray can
/// read the setup helper's last error.
const USERS_READ: &str = "(A;OICI;0x1200a9;;;BU)";

/// Why a folder is not safe to write in. Nothing may be written there, not even through a fallback.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("{} is a junction or symbolic link", .0.display())]
    ReparsePoint(PathBuf),
    #[error("{} is not a folder", .0.display())]
    NotAFolder(PathBuf),
    #[error("{} is owned by {owner}, who is not trusted with it", path.display())]
    Owner { path: PathBuf, owner: String },
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

impl Refusal {
    fn io(path: &Path, source: impl Into<io::Error>) -> Self {
        Self::Io { path: path.to_owned(), source: source.into() }
    }
}

/// Makes `root\levels...` safe to write in, creating what is missing, and returns its path. `root` is
/// trusted as it is (`%ProgramData%`). Every level below it must be owned by one of `owners` (SIDs), who
/// get full control of it, with read access for Users; the first owns any folder made.
pub fn prepare(root: &Path, levels: &[&str], owners: &[&str]) -> Result<PathBuf, Refusal> {
    let template = Template::new(owners).map_err(|e| Refusal::io(root, e))?;
    let mut path = root.to_owned();
    for (depth, name) in levels.iter().enumerate() {
        path.push(name);
        let mut folder = Folder::open_or_create(&path, &template)?;
        let mut dacl = folder.check(owners)?;
        if depth + 1 == levels.len() && dacl != template.dacl {
            drop(folder);
            // Links are removed, never followed (std opens each entry without reparsing).
            std::fs::remove_dir_all(&path).map_err(|e| Refusal::io(&path, e))?;
            folder = Folder::open_or_create(&path, &template)?;
            dacl = folder.check(owners)?;
        }
        // Outer levels are corrected in place. An innermost one that still differs was made by a trusted
        // owner in the meantime, under a parent already protected, so no user can have reached into it.
        if dacl != template.dacl {
            folder.protect(&template)?;
        }
    }
    Ok(path)
}

/// The security descriptor protected folders get, and its DACL in SDDL form, which is how a folder's
/// DACL is compared with it.
struct Template {
    descriptor: SecurityDescriptor,
    dacl: String,
}

impl Template {
    fn new(owners: &[&str]) -> io::Result<Self> {
        let Some(creator) = owners.first() else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no trusted owner"));
        };
        let full = owners.iter().map(|sid| format!("(A;OICI;FA;;;{sid})")).collect::<Vec<_>>().concat();
        // Exactly as NTFS stores it, both on a folder made with it and on one it is set on: protected,
        // without the auto-inherited flag, which would make every comparison differ.
        let descriptor = SecurityDescriptor::from_sddl(&format!("O:{creator}D:P{full}{USERS_READ}"))?;
        let dacl = dacl_sddl(descriptor.as_ptr())?;
        Ok(Self { descriptor, dacl })
    }
}

/// A folder held by a handle to the directory entry itself, not to what a reparse point there leads to.
struct Folder {
    path: PathBuf,
    handle: Owned<HANDLE>,
}

impl Folder {
    /// Makes the folder with `template`'s security if nothing is at `path`, then opens what is there.
    fn open_or_create(path: &Path, template: &Template) -> Result<Self, Refusal> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_u32::<SECURITY_ATTRIBUTES>(),
            lpSecurityDescriptor: template.descriptor.as_ptr().0,
            bInheritHandle: false.into(),
        };
        // SAFETY: valid path; `attributes` and its descriptor outlive the call.
        match unsafe { CreateDirectoryW(&HSTRING::from(path.as_os_str()), Some(&raw const attributes)) } {
            Err(e) if e.code() != ERROR_ALREADY_EXISTS.to_hresult() => return Err(Refusal::io(path, e)),
            _ => {}
        }
        Self::open(path)
    }

    fn open(path: &Path) -> Result<Self, Refusal> {
        // SAFETY: valid path; no security attributes or template file.
        let handle = unsafe {
            CreateFileW(
                &HSTRING::from(path.as_os_str()),
                (READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| Refusal::io(path, e))?;
        // SAFETY: a fresh handle we exclusively own.
        Ok(Self { path: path.to_owned(), handle: unsafe { Owned::new(handle) } })
    }

    /// Refuses anything but a real folder owned by one of `owners`. Returns its DACL in SDDL form.
    fn check(&self, owners: &[&str]) -> Result<String, Refusal> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: valid handle opened with FILE_READ_ATTRIBUTES; `info` is a valid out pointer.
        unsafe { GetFileInformationByHandle(*self.handle, &raw mut info) }
            .map_err(|e| Refusal::io(&self.path, e))?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(Refusal::ReparsePoint(self.path.clone()));
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
            return Err(Refusal::NotAFolder(self.path.clone()));
        }
        let (owner, dacl) = self.security().map_err(|e| Refusal::io(&self.path, e))?;
        if !owners.contains(&owner.as_str()) {
            return Err(Refusal::Owner { path: self.path.clone(), owner });
        }
        Ok(dacl)
    }

    /// The folder's owner SID and its DACL in SDDL form.
    fn security(&self) -> io::Result<(String, String)> {
        let mut owner = PSID::default();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid handle opened with READ_CONTROL; the out pointers are valid. `owner` points into
        // `descriptor`, which is freed after the last use of `owner`.
        unsafe {
            GetSecurityInfo(
                *self.handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&raw mut owner),
                None,
                None,
                None,
                Some(&raw mut descriptor),
            )
        }
        .ok()?;
        // SAFETY: GetSecurityInfo allocated `descriptor` with LocalAlloc and handed it to us.
        let descriptor = unsafe { SecurityDescriptor::from_local(descriptor) };
        Ok((sid_string(owner)?, dacl_sddl(descriptor.as_ptr())?))
    }

    /// Replaces the folder's own DACL with the template's, protected from inheritance. A kernel object
    /// call rather than `SetSecurityInfo`, which would also rewrite the ACLs of everything inside.
    fn protect(&self, template: &Template) -> Result<(), Refusal> {
        // SAFETY: valid handle opened with WRITE_DAC; the descriptor is valid for the call.
        unsafe {
            SetKernelObjectSecurity(
                *self.handle,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                template.descriptor.as_ptr(),
            )
        }
        .map_err(|e| Refusal::io(&self.path, e))
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is a valid SID; `text` receives a LocalAlloc'd string.
    unsafe { ConvertSidToStringSidW(sid, &raw mut text) }?;
    take_local_string(text)
}

fn dacl_sddl(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `descriptor` is a valid security descriptor; `text` receives a LocalAlloc'd string.
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &raw mut text,
            None,
        )
    }?;
    take_local_string(text)
}

/// Copies and frees a string a conversion function allocated with `LocalAlloc`.
fn take_local_string(text: PWSTR) -> io::Result<String> {
    // SAFETY: a valid NUL-terminated string, read before it is freed.
    let copy = unsafe { text.to_string() };
    // SAFETY: allocated with LocalAlloc by the function that returned it, and freed only here.
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    copy.map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use std::fs;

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

    /// Who owns the folders this process makes: the user, or Administrators when elevated (as in CI).
    fn owner_of_own_folders(scratch: &Scratch) -> String {
        let dir = scratch.0.join("probe");
        fs::create_dir(&dir).unwrap();
        let owner = Folder::open(&dir).unwrap().security().unwrap().0;
        fs::remove_dir(&dir).unwrap();
        owner
    }

    fn dacl(path: &Path) -> String {
        Folder::open(path).unwrap().security().unwrap().1
    }

    fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J: {made:?}");
    }

    const LEVELS: &[&str] = &["autogamma", "logs"];

    #[test]
    fn makes_every_level_protected_and_owned_by_the_first_owner() {
        let root = Scratch::new("protected-new");
        let me = owner_of_own_folders(&root);
        let owners = [me.as_str()];
        let logs = prepare(&root.0, LEVELS, &owners).unwrap();
        assert_eq!(logs, root.0.join("autogamma").join("logs"));
        let template = Template::new(&owners).unwrap();
        assert!(template.dacl.starts_with("D:P"), "{}", template.dacl);
        for path in [root.0.join("autogamma"), logs.clone()] {
            let (owner, dacl) = Folder::open(&path).unwrap().security().unwrap();
            assert_eq!(owner, me);
            assert_eq!(dacl, template.dacl, "{}", path.display());
        }
        fs::write(logs.join("service.log"), "x").unwrap();
    }

    #[test]
    fn keeps_a_folder_it_already_protected() {
        let root = Scratch::new("protected-again");
        let me = owner_of_own_folders(&root);
        let logs = prepare(&root.0, LEVELS, &[&me]).unwrap();
        fs::write(logs.join("service.log"), "yesterday").unwrap();
        prepare(&root.0, LEVELS, &[&me]).unwrap();
        assert_eq!(fs::read_to_string(logs.join("service.log")).unwrap(), "yesterday");
    }

    #[test]
    fn refuses_a_junction_at_either_level_and_leaves_its_target_alone() {
        let root = Scratch::new("protected-junction");
        let me = owner_of_own_folders(&root);
        let elsewhere = root.0.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("system.dll"), "x").unwrap();
        let untouched = dacl(&elsewhere);

        let top = root.0.join("top");
        fs::create_dir(&top).unwrap();
        junction(&top.join("autogamma"), &elsewhere);
        let refused = prepare(&top, LEVELS, &[&me]).unwrap_err();
        assert!(matches!(&refused, Refusal::ReparsePoint(p) if p.ends_with("autogamma")), "{refused}");

        let inner = root.0.join("inner");
        fs::create_dir_all(inner.join("autogamma")).unwrap();
        junction(&inner.join("autogamma").join("logs"), &elsewhere);
        let refused = prepare(&inner, LEVELS, &[&me]).unwrap_err();
        assert!(matches!(&refused, Refusal::ReparsePoint(p) if p.ends_with("logs")), "{refused}");

        let names: Vec<_> = fs::read_dir(&elsewhere).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["system.dll"]);
        assert_eq!(dacl(&elsewhere), untouched);
    }

    #[test]
    fn refuses_a_folder_owned_by_someone_untrusted() {
        let root = Scratch::new("protected-owner");
        let me = owner_of_own_folders(&root);
        let app = root.0.join("autogamma");
        fs::create_dir(&app).unwrap();
        let before = dacl(&app);
        let stranger = if me == "S-1-5-18" { "S-1-5-32-544" } else { "S-1-5-18" };
        let refused = prepare(&root.0, LEVELS, &[stranger]).unwrap_err();
        assert!(matches!(&refused, Refusal::Owner { owner, .. } if *owner == me), "{refused}");
        assert_eq!(dacl(&app), before, "the DACL of a refused folder is left alone");
        assert!(!app.join("logs").exists());
    }

    #[test]
    fn refuses_a_file_in_place_of_a_folder() {
        let root = Scratch::new("protected-file");
        let me = owner_of_own_folders(&root);
        fs::write(root.0.join("autogamma"), "x").unwrap();
        let refused = prepare(&root.0, LEVELS, &[&me]).unwrap_err();
        assert!(matches!(refused, Refusal::NotAFolder(_)), "{refused}");
    }

    /// An install made before folders were protected: both levels carry the ACL inherited from their
    /// parent, a user has planted a future log file and a junction in the log folder, and the old
    /// service still has its log file open.
    #[test]
    fn protects_an_older_parent_in_place_and_starts_its_log_folder_over() {
        let root = Scratch::new("protected-old");
        let me = owner_of_own_folders(&root);
        let app = root.0.join("autogamma");
        let logs = app.join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(app.join("other.txt"), "kept").unwrap();
        fs::write(logs.join("service.2099-01-01.log"), "planted").unwrap();
        let elsewhere = root.0.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("keep.txt"), "x").unwrap();
        junction(&logs.join("linked"), &elsewhere);
        let open_log = fs::File::create(logs.join("service.2098-12-31.log")).unwrap();

        assert_eq!(prepare(&root.0, LEVELS, &[&me]).unwrap(), logs);
        drop(open_log);

        let template = Template::new(&[&me]).unwrap();
        assert_eq!(dacl(&app), template.dacl);
        assert_eq!(fs::read_to_string(app.join("other.txt")).unwrap(), "kept");
        assert_eq!(dacl(&logs), template.dacl);
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 0, "the old log folder's contents are gone");
        assert!(elsewhere.join("keep.txt").exists(), "a junction is removed, not followed");
    }
}
