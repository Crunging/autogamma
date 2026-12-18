//! Notices from Windows of changes the tray would otherwise only find by polling.
//!
//! - A monitor's stored settings changed. Windows keeps each monitor's SDR content brightness (among
//!   other things) under one registry key and writes it on every step of the slider, a moment before
//!   the new level can be read from the display. No window message says so.
//! - Something in the settings folder changed: the settings file was saved.
//!
//! One thread waits for both and posts a window message for each. Either can be missing (the key on
//! a Windows that keeps these elsewhere, the folder on a profile without one): the heartbeat finds
//! the same changes within a second or two, as it did before there were notices.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindFirstChangeNotificationW,
    FindNextChangeNotification,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
    RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForMultipleObjects};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{HSTRING, Owned, PCWSTR, w};

/// Where Windows keeps what it remembers per monitor, the SDR content brightness included.
const MONITOR_STORE: PCWSTR = w!(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers\MonitorDataStore");

/// Set while a monitor-settings message is posted and not yet handled: the slider writes the key
/// some two hundred times a second while it is dragged, and one message says as much as many.
static MONITORS_POSTED: AtomicBool = AtomicBool::new(false);

/// The app has the monitor-settings message: the next notice posts another.
pub(super) fn monitors_seen() {
    MONITORS_POSTED.store(false, Ordering::Release);
}

/// Where the notices go.
#[derive(Clone, Copy, Debug)]
pub(super) struct Target {
    pub hwnd: usize,
    /// Posted when a monitor's stored settings changed.
    pub monitors_changed: u32,
    /// Posted when something in the settings folder changed.
    pub settings_touched: u32,
}

impl Target {
    /// Whether the message was posted.
    fn post(self, message: u32) -> bool {
        let hwnd = HWND(std::ptr::with_exposed_provenance_mut(self.hwnd));
        // SAFETY: PostMessageW is thread-safe; a stale window just makes it fail.
        unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }.is_ok()
    }
}

/// Starts the thread that waits for notices, for the life of the process. `settings_dir`: the folder
/// the settings file is in, if there is one.
pub(super) fn spawn(target: Target, settings_dir: Option<PathBuf>) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("notices".into()).spawn(move || run(target, settings_dir.as_deref()))
}

/// Something to wait on.
enum Source {
    Monitors {
        key: Owned<HKEY>,
        changed: Owned<HANDLE>,
    },
    /// A change-notification handle. Never closed: the thread runs until the process ends.
    Folder(HANDLE),
}

impl Source {
    fn monitors() -> windows::core::Result<Self> {
        let mut key = HKEY::default();
        // SAFETY: a constant path, and `key` receives the handle.
        unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, MONITOR_STORE, None, KEY_NOTIFY, &raw mut key) }.ok()?;
        // SAFETY: a fresh key we own (closed on drop).
        let key = unsafe { Owned::new(key) };
        // SAFETY: an unnamed auto-reset event, not signalled.
        let changed = unsafe { CreateEventW(None, false, false, None) }?;
        // SAFETY: a fresh handle we own (closed on drop).
        let source = Self::Monitors { key, changed: unsafe { Owned::new(changed) } };
        source.arm()?;
        Ok(source)
    }

    fn folder(dir: &Path) -> windows::core::Result<Self> {
        // The folder appears with the first save otherwise, and nothing would say so.
        let _ = std::fs::create_dir_all(dir);
        // A save replaces the file (a rename); an editor may write it in place.
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: a valid path.
        let handle = unsafe { FindFirstChangeNotificationW(&HSTRING::from(dir), false, filter) }?;
        Ok(Self::Folder(handle))
    }

    fn handle(&self) -> HANDLE {
        match self {
            Self::Monitors { changed, .. } => **changed,
            Self::Folder(handle) => *handle,
        }
    }

    /// Asks for the next notice. A registry notice is good for one change.
    fn arm(&self) -> windows::core::Result<()> {
        match self {
            Self::Monitors { key, changed } => {
                let filter = REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET;
                // SAFETY: a key and an event we own; asynchronous, so the event is set on a change.
                unsafe { RegNotifyChangeKeyValue(**key, true, filter, Some(**changed), true) }.ok()
            }
            // SAFETY: a change-notification handle.
            Self::Folder(handle) => unsafe { FindNextChangeNotification(*handle) },
        }
    }

    const fn name(&self) -> &'static str {
        match self {
            Self::Monitors { .. } => "monitor settings",
            Self::Folder(_) => "settings folder",
        }
    }

    fn notify(&self, target: Target) {
        match self {
            // Handling the message re-arms the next post; a message never posted could not.
            Self::Monitors { .. } => {
                if !MONITORS_POSTED.swap(true, Ordering::AcqRel) && !target.post(target.monitors_changed) {
                    monitors_seen();
                }
            }
            Self::Folder(_) => {
                target.post(target.settings_touched);
            }
        }
    }
}

fn run(target: Target, settings_dir: Option<&Path>) {
    let mut sources = Vec::new();
    for (name, source) in [
        ("monitor settings", Some(Source::monitors())),
        ("settings folder", settings_dir.map(Source::folder)),
    ] {
        match source {
            Some(Ok(source)) => sources.push(source),
            Some(Err(e)) => tracing::warn!("no notices of {name} changes (the heartbeat still checks): {e}"),
            None => {}
        }
    }
    while !sources.is_empty() {
        let handles: Vec<HANDLE> = sources.iter().map(Source::handle).collect();
        // SAFETY: handles the sources own, alive for the call.
        let woke = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        let index = usize::try_from(woke.0.wrapping_sub(WAIT_OBJECT_0.0)).unwrap_or(usize::MAX);
        let Some(source) = sources.get(index) else {
            tracing::warn!(result = woke.0, "waiting for notices failed (the heartbeat still checks)");
            return;
        };
        // Armed again before telling the app: a change in between is then not missed.
        let armed = source.arm();
        source.notify(target);
        if let Err(e) = armed {
            tracing::warn!("no more notices of {} changes (the heartbeat still checks): {e}", source.name());
            sources.remove(index);
        }
    }
}
