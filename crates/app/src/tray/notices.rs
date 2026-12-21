//! Notices from Windows that a monitor's stored settings changed. Windows keeps each monitor's SDR
//! content brightness (among other things) under one registry key and writes it on every step of the
//! slider, a moment before the new level can be read from the display. No window message says so.
//!
//! One thread waits for changes to the key and posts a window message for each. The key can be
//! missing (on a Windows that keeps these elsewhere): the heartbeat finds the same changes within a
//! second or two, as it did before there were notices.

use std::io;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
    RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Owned, PCWSTR, w};

use super::{Coalesced, WM_APP_MONITORS};

/// Where Windows keeps what it remembers per monitor, the SDR content brightness included.
const MONITOR_STORE: PCWSTR = w!(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers\MonitorDataStore");

/// Tells the app that a monitor's settings changed. The slider writes the key some two hundred times a
/// second while it is dragged.
pub(super) static MONITORS: Coalesced = Coalesced::new(WM_APP_MONITORS);

/// Starts the thread that waits for notices, for the life of the process.
pub(super) fn spawn() -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("notices".into()).spawn(run)
}

/// The monitor store's key, and the event a change to it sets.
struct Monitors {
    key: Owned<HKEY>,
    changed: Owned<HANDLE>,
}

impl Monitors {
    fn open() -> windows::core::Result<Self> {
        let mut key = HKEY::default();
        // SAFETY: a constant path, and `key` receives the handle.
        unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, MONITOR_STORE, None, KEY_NOTIFY, &raw mut key) }.ok()?;
        // SAFETY: a fresh key we own (closed on drop).
        let key = unsafe { Owned::new(key) };
        // SAFETY: an unnamed auto-reset event, not signalled.
        let changed = unsafe { CreateEventW(None, false, false, None) }?;
        // SAFETY: a fresh handle we own (closed on drop).
        let monitors = Self { key, changed: unsafe { Owned::new(changed) } };
        monitors.arm()?;
        Ok(monitors)
    }

    /// Asks for the next notice. A registry notice is good for one change.
    fn arm(&self) -> windows::core::Result<()> {
        let filter = REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET;
        // SAFETY: a key and an event we own; asynchronous, so the event is set on a change.
        unsafe { RegNotifyChangeKeyValue(*self.key, true, filter, Some(*self.changed), true) }.ok()
    }
}

fn run() {
    let monitors = match Monitors::open() {
        Ok(monitors) => monitors,
        Err(e) => {
            tracing::warn!("no notices of monitor settings changes (the heartbeat still checks): {e}");
            return;
        }
    };
    loop {
        // SAFETY: an event `monitors` owns, alive for the call.
        let woke = unsafe { WaitForSingleObject(*monitors.changed, INFINITE) };
        if woke != WAIT_OBJECT_0 {
            tracing::warn!(result = woke.0, "waiting for notices failed (the heartbeat still checks)");
            return;
        }
        // Armed again before telling the app: a change in between is then not missed.
        let armed = monitors.arm();
        MONITORS.post();
        if let Err(e) = armed {
            tracing::warn!("no more notices of monitor settings changes (the heartbeat still checks): {e}");
            return;
        }
    }
}
