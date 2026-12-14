//! Folders that SYSTEM and the elevated setup helper write in, out of standard users' reach.
//!
//! Every user may create folders and files in `%ProgramData%`, and a folder made there inherits that.
//! So a user could create `%ProgramData%\autogamma` before the first install, or leave a junction, a
//! link or a file named like tomorrow's log in a folder an older version made, and have SYSTEM write
//! wherever that leads. [`prepare`] walks down to the folder one level at a time and uses a level only
//! if, seen through a handle opened without following reparse points, it is a real folder (not a
//! junction, link or file), owned by SYSTEM or Administrators, whose DACL is exactly the protected one
//! the folders it makes get: SYSTEM and Administrators full control, Users read, inherited by
//! everything made inside.
//!
//! Anything else at that name is removed without following it (a folder with everything in it, links
//! inside removed rather than followed), and the folder is made again with that DACL, once. If the
//! removal or the making fails, or what is there afterwards still does not pass (someone made it again
//! in between), the folder is refused and nothing may be written there.
//!
//! A folder is replaced rather than repaired because neither its owner nor a corrected DACL says who
//! can still change it. Changing a DACL does not revoke handles opened under the old one, so a user may
//! hold one that lets them add entries, or rename the folder away and put a junction in its place. A
//! folder owned by Administrators may be one a user was allowed to delete elsewhere and moved here. And
//! "Administrators" means the group itself: an administrator's own account owns what it makes when not
//! elevated, so a folder it owns proves nothing. A folder made here, with the protected DACL from the
//! start, has no such past, and a user cannot move one in: it gives them no delete access.
//!
//! A level that passes cannot be renamed or replaced by a standard user: it gives them no delete
//! access, and neither it nor `%ProgramData%` gives them delete-child access. So the path keeps naming
//! the folders that were checked, and callers write through it.

use std::io;
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    OPEN_EXISTING, READ_CONTROL,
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
    #[error("{} does not have the protected DACL", .0.display())]
    Dacl(PathBuf),
    #[error("{} does not let its trusted owners read its security", .0.display())]
    Unreadable(PathBuf),
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

impl Refusal {
    fn io(path: &Path, source: impl Into<io::Error>) -> Self {
        Self::Io { path: path.to_owned(), source: source.into() }
    }

    /// Whether the refusal is about what is at the path, which can then be replaced, rather than a
    /// failure to look at it or to make it.
    const fn is_about_the_entry(&self) -> bool {
        !matches!(self, Self::Io { .. })
    }
}

/// Makes `root\levels...` safe to write in, replacing what is not, and returns its path. `root` is
/// trusted as it is (`%ProgramData%`). Every level below it must be owned by one of `owners` (SIDs), who
/// get full control of it, with read access for Users; the first owns any folder made.
pub fn prepare(root: &Path, levels: &[&str], owners: &[&str]) -> Result<PathBuf, Refusal> {
    let template = Template::new(owners).map_err(|e| Refusal::io(root, e))?;
    let mut path = root.to_owned();
    for name in levels {
        path.push(name);
        match make(&path, &template, owners) {
            Err(refusal) if refusal.is_about_the_entry() => {
                remove(&path).map_err(|e| Refusal::io(&path, e))?;
                // Once: a second failure means someone is making it again, and only ends in a refusal.
                make(&path, &template, owners)?;
            }
            result => result?,
        }
    }
    Ok(path)
}

/// Makes the folder at `path` with `template`'s security if nothing is there, then checks what is.
fn make(path: &Path, template: &Template, owners: &[&str]) -> Result<(), Refusal> {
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
    let entry = Entry::open(path)?;
    let (owner, dacl) = entry.check()?;
    if !owners.contains(&owner.as_str()) {
        return Err(Refusal::Owner { path: path.to_owned(), owner });
    }
    if dacl != template.dacl {
        return Err(Refusal::Dacl(path.to_owned()));
    }
    Ok(())
}

/// Removes what is at `path` without following it: the junction, link or file itself, or a folder with
/// everything in it. If it changes in between, this removes the new entry the same way, or fails.
fn remove(path: &Path) -> io::Result<()> {
    let attributes = std::fs::symlink_metadata(path)?.file_attributes();
    let folder = attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        // RemoveDirectoryW and DeleteFileW remove a junction or link, not its target.
        if folder { std::fs::remove_dir(path) } else { std::fs::remove_file(path) }
    } else if folder {
        // Opens each entry without reparsing, and removes links inside rather than following them.
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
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
        // Exactly as NTFS stores it on a folder made with it: protected, without the auto-inherited
        // flag, which would make every comparison differ.
        let descriptor = SecurityDescriptor::from_sddl(&format!("O:{creator}D:P{full}{USERS_READ}"))?;
        let dacl = dacl_sddl(descriptor.as_ptr())?;
        Ok(Self { descriptor, dacl })
    }
}

/// What is at a path, held by a handle to the entry itself, not to what a reparse point there leads to.
struct Entry {
    path: PathBuf,
    handle: Owned<HANDLE>,
}

impl Entry {
    fn open(path: &Path) -> Result<Self, Refusal> {
        // SAFETY: valid path; no security attributes or template file.
        let opened = unsafe {
            CreateFileW(
                &HSTRING::from(path.as_os_str()),
                (READ_CONTROL | FILE_READ_ATTRIBUTES).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        };
        match opened {
            // SAFETY: a fresh handle we exclusively own.
            Ok(handle) => Ok(Self { path: path.to_owned(), handle: unsafe { Owned::new(handle) } }),
            // Every folder made here lets its owners read it, so this one was not made here.
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                Err(Refusal::Unreadable(path.to_owned()))
            }
            Err(e) => Err(Refusal::io(path, e)),
        }
    }

    /// Refuses anything but a real folder. Returns its owner SID and its DACL in SDDL form.
    fn check(&self) -> Result<(String, String), Refusal> {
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
        self.security().map_err(|e| Refusal::io(&self.path, e))
    }

    /// The entry's owner SID and its DACL in SDDL form.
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
    use std::os::windows::fs::OpenOptionsExt as _;

    use windows::Win32::Security::{
        GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION, SetKernelObjectSecurity, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{WRITE_DAC, WRITE_OWNER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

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

    const LEVELS: &[&str] = &["autogamma", "logs"];

    /// Who owns the folders this process makes: its user, or Administrators when elevated with UAC on.
    fn owner_of_own_folders(scratch: &Scratch) -> String {
        let dir = scratch.0.join("probe");
        fs::create_dir(&dir).unwrap();
        let owner = Entry::open(&dir).unwrap().security().unwrap().0;
        fs::remove_dir(&dir).unwrap();
        owner
    }

    /// The SID of the account this process runs as.
    fn token_user() -> String {
        let mut token = HANDLE::default();
        // SAFETY: no preconditions; returns a pseudo handle that needs no closing.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `process` is valid; `token` receives a handle we own.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.unwrap();
        // SAFETY: OpenProcessToken succeeded.
        let token = unsafe { Owned::new(token) };
        let mut buffer = [0u64; 64];
        let mut len = 0;
        // SAFETY: the buffer is large enough for a TOKEN_USER and its SID, and suitably aligned.
        unsafe {
            GetTokenInformation(
                *token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                size_u32::<[u64; 64]>(),
                &raw mut len,
            )
        }
        .unwrap();
        // SAFETY: GetTokenInformation filled the buffer with a TOKEN_USER.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        sid_string(user.User.Sid).unwrap()
    }

    fn security(path: &Path) -> (String, String) {
        Entry::open(path).unwrap().security().unwrap()
    }

    /// Sets the owner and protected DACL of `path` from `sddl`, without touching what is inside.
    fn set_security(path: &Path, sddl: &str) {
        // SAFETY: valid path; no security attributes or template file.
        let handle = unsafe {
            CreateFileW(
                &HSTRING::from(path.as_os_str()),
                (WRITE_OWNER | WRITE_DAC).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .unwrap();
        // SAFETY: a fresh handle we exclusively own.
        let handle = unsafe { Owned::new(handle) };
        let descriptor = SecurityDescriptor::from_sddl(sddl).unwrap();
        // SAFETY: valid handle opened with WRITE_OWNER and WRITE_DAC; valid descriptor.
        unsafe {
            SetKernelObjectSecurity(
                *handle,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor.as_ptr(),
            )
        }
        .unwrap();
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

    /// A folder a planted junction leads to, with a file in it.
    struct Target(PathBuf, String);

    impl Target {
        fn new(scratch: &Scratch) -> Self {
            let dir = scratch.0.join("elsewhere");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("system.dll"), "x").unwrap();
            let dacl = security(&dir).1;
            Self(dir, dacl)
        }

        fn assert_untouched(&self) {
            let names: Vec<_> = fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(names, ["system.dll"], "the junction's target was followed");
            assert_eq!(security(&self.0).1, self.1, "the junction's target's DACL changed");
        }
    }

    /// A tree an older version or a user made: both levels with the inherited ACL, a future log file and
    /// a junction in each.
    fn planted_tree(root: &Path, target: &Target) -> PathBuf {
        let app = root.join("autogamma");
        let logs = app.join("logs");
        fs::create_dir_all(&logs).unwrap();
        for dir in [&app, &logs] {
            fs::write(dir.join("service.2099-01-01.log"), "planted").unwrap();
            junction(&dir.join("linked"), &target.0);
        }
        app
    }

    /// Both levels are protected folders made here, with nothing in them.
    fn assert_fresh(root: &Path, owners: &[&str]) {
        let template = Template::new(owners).unwrap();
        let app = root.join("autogamma");
        for (path, contents) in [(app.clone(), 1), (app.join("logs"), 0)] {
            let (owner, dacl) = security(&path);
            assert_eq!(owner, owners[0], "{}", path.display());
            assert_eq!(dacl, template.dacl, "{}", path.display());
            assert_eq!(fs::read_dir(&path).unwrap().count(), contents, "{}", path.display());
        }
    }

    #[test]
    fn makes_every_level_protected_and_owned_by_the_first_owner() {
        let root = Scratch::new("protected-new");
        let me = owner_of_own_folders(&root);
        let logs = prepare(&root.0, LEVELS, &[&me]).unwrap();
        assert_eq!(logs, root.0.join("autogamma").join("logs"));
        assert!(Template::new(&[&me]).unwrap().dacl.starts_with("D:P("));
        assert_fresh(&root.0, &[&me]);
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
    fn replaces_a_junction_or_a_file_at_either_level() {
        for (case, level, junction_there) in [
            ("top-junction", 0, true),
            ("top-file", 0, false),
            ("inner-junction", 1, true),
            ("inner-file", 1, false),
        ] {
            let root = Scratch::new(&format!("protected-{case}"));
            let me = owner_of_own_folders(&root);
            let target = Target::new(&root);
            let top = root.0.join("top");
            fs::create_dir(&top).unwrap();
            // The levels above are already protected, so only this one is in question.
            let at = prepare(&top, &LEVELS[..level], &[&me]).unwrap().join(LEVELS[level]);
            if junction_there {
                junction(&at, &target.0);
            } else {
                fs::write(&at, "x").unwrap();
            }
            // With a trusted owner and the protected DACL, only what it is gives it away.
            set_security(&at, &format!("O:{me}{}", Template::new(&[&me]).unwrap().dacl));

            prepare(&top, LEVELS, &[&me]).unwrap();
            assert_fresh(&top, &[&me]);
            target.assert_untouched();
        }
    }

    /// An install made before folders were protected: both levels carry the inherited ACL, a user has
    /// planted future log files and junctions, and the old service still has its log file open.
    #[test]
    fn starts_over_a_tree_made_under_the_inherited_acl() {
        let root = Scratch::new("protected-old");
        let me = owner_of_own_folders(&root);
        let target = Target::new(&root);
        let top = root.0.join("top");
        fs::create_dir(&top).unwrap();
        let app = planted_tree(&top, &target);
        let open_log = fs::File::create(app.join("logs").join("service.2098-12-31.log")).unwrap();

        prepare(&top, LEVELS, &[&me]).unwrap();
        drop(open_log);
        assert_fresh(&top, &[&me]);
        target.assert_untouched();
    }

    /// A user's folder carrying exactly the protected DACL fails on its owner alone. Unelevated, this
    /// process can only make folders owned by its own account, so the folder made in its place cannot be
    /// owned by a trusted one either: the replacement fails, and nothing is left to write in.
    #[test]
    fn a_folder_owned_by_an_untrusted_account_is_removed_and_a_failed_replacement_refused() {
        let root = Scratch::new("protected-owner");
        let me = owner_of_own_folders(&root);
        let stranger = if me == "S-1-5-18" { "S-1-5-32-544" } else { "S-1-5-18" };
        let target = Target::new(&root);
        let top = root.0.join("top");
        fs::create_dir(&top).unwrap();
        let app = planted_tree(&top, &target);
        let protected = Template::new(&[stranger]).unwrap().dacl;
        set_security(&app, &format!("O:{me}{protected}"));

        let refused = prepare(&top, LEVELS, &[stranger]).unwrap_err();
        assert!(matches!(&refused, Refusal::Io { path, .. } if *path == app), "{refused}");
        assert!(!app.exists(), "the untrusted folder is gone and none was made");
        target.assert_untouched();
    }

    /// The case above as it happens with UAC off: the folder an earlier version's setup helper made is
    /// owned by the administrator's own account. Needs a process that can make folders owned by
    /// Administrators as well as by its own account: an elevated one, as in CI.
    #[test]
    fn a_tree_owned_by_an_administrators_own_account_is_replaced() {
        if !crate::win::is_elevated() {
            assert!(std::env::var_os("CI").is_none(), "CI runs elevated, so this must run there");
            eprintln!("skipped: needs an elevated process");
            return;
        }
        let root = Scratch::new("protected-uac-off");
        let target = Target::new(&root);
        let top = root.0.join("top");
        fs::create_dir(&top).unwrap();
        let app = planted_tree(&top, &target);
        let protected = Template::new(ADMINISTRATORS_AND_SYSTEM).unwrap().dacl;
        set_security(&app, &format!("O:{}{protected}", token_user()));

        prepare(&top, LEVELS, ADMINISTRATORS_AND_SYSTEM).unwrap();
        assert_fresh(&top, ADMINISTRATORS_AND_SYSTEM);
        target.assert_untouched();
    }

    #[test]
    fn a_removal_that_fails_is_refused_and_nothing_is_written() {
        let root = Scratch::new("protected-held");
        let me = owner_of_own_folders(&root);
        let target = Target::new(&root);
        let top = root.0.join("top");
        fs::create_dir(&top).unwrap();
        let app = planted_tree(&top, &target);
        let held = app.join("logs").join("held.log");
        let holder = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&held)
            .unwrap();

        let refused = prepare(&top, LEVELS, &[&me]).unwrap_err();
        assert!(matches!(&refused, Refusal::Io { path, .. } if *path == app), "{refused}");
        assert!(held.exists());
        assert_ne!(security(&app).1, Template::new(&[&me]).unwrap().dacl, "nothing was made trusted");
        drop(holder);
        target.assert_untouched();
    }
}
