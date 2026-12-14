//! Read-only window and process queries on the interactive desktop.
//!
//! Nothing here opens a handle to another process or touches its memory: window facts come from
//! user32/DWM, process names and parents from a Toolhelp snapshot (the system process list). That keeps
//! autogamma invisible to anti-cheat drivers that watch for handles opened on the game.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use autogamma_core::resolve::Desktop;
use autogamma_core::{Hwnd, Pid};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONULL, MonitorFromWindow};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GetAncestor, GetClassNameW, GetClientRect, GetForegroundWindow,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, Owned};

use crate::win::{from_hwnd, from_wide, size_u32, to_hwnd};

/// The process that owns `hwnd`, or `None` if the window is gone.
#[must_use]
pub fn window_owner(hwnd: Hwnd) -> Option<Pid> {
    let mut pid = 0u32;
    // SAFETY: GetWindowThreadProcessId validates the handle and writes only to `pid`.
    let tid = unsafe { GetWindowThreadProcessId(to_hwnd(hwnd), Some(&raw mut pid)) };
    (tid != 0).then_some(Pid(pid))
}

/// The top-level window containing `hwnd`.
#[must_use]
pub fn window_root(hwnd: Hwnd) -> Option<Hwnd> {
    // SAFETY: GetAncestor validates the handle.
    let root = unsafe { GetAncestor(to_hwnd(hwnd), GA_ROOT) };
    (!root.is_invalid()).then(|| from_hwnd(root))
}

#[must_use]
pub fn window_exists(hwnd: Hwnd) -> bool {
    // SAFETY: IsWindow accepts any value.
    unsafe { IsWindow(Some(to_hwnd(hwnd))) }.as_bool()
}

/// The window's class name (`Shell_TrayWnd`).
#[must_use]
pub fn window_class(hwnd: Hwnd) -> Option<String> {
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is writable for its length; the call validates the handle.
    let len = unsafe { GetClassNameW(to_hwnd(hwnd), &mut buf) };
    (len > 0).then(|| from_wide(&buf[..len.unsigned_abs() as usize]))
}

/// The monitor a window is on, if it is visible to the user: not minimized, hidden or cloaked (on
/// another virtual desktop, a suspended UWP app, a window mid-animation to nowhere).
#[must_use]
pub fn visible_monitor(hwnd: Hwnd) -> Option<HMONITOR> {
    let h = to_hwnd(hwnd);
    // SAFETY: both calls validate the handle and only read window state.
    let shown = unsafe { IsWindowVisible(h) }.as_bool() && !unsafe { IsIconic(h) }.as_bool();
    if !shown || is_cloaked(h) {
        return None;
    }
    monitor_of(hwnd)
}

/// The monitor with the largest overlap with the window, or `None` if it is on none.
#[must_use]
pub fn monitor_of(hwnd: Hwnd) -> Option<HMONITOR> {
    // SAFETY: MonitorFromWindow validates the handle.
    let monitor = unsafe { MonitorFromWindow(to_hwnd(hwnd), MONITOR_DEFAULTTONULL) };
    (!monitor.is_invalid()).then_some(monitor)
}

/// The size of the window's client area in physical pixels, whatever this process's DPI awareness.
/// `None` if the window is gone or has no client area (minimized).
#[must_use]
pub fn client_size(hwnd: Hwnd) -> Option<(u32, u32)> {
    let mut rect = RECT::default();
    // A DPI-unaware caller would get the window's size scaled to 96 DPI; swapchain sizes are physical.
    // SAFETY: thread-local setting, restored below; the context constant is valid.
    let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // SAFETY: GetClientRect validates the handle and writes only to `rect`.
    let read = unsafe { GetClientRect(to_hwnd(hwnd), &raw mut rect) };
    if !previous.is_invalid() {
        // SAFETY: restores the context this thread had.
        unsafe { SetThreadDpiAwarenessContext(previous) };
    }
    read.ok()?;
    let width = u32::try_from(rect.right - rect.left).ok()?;
    let height = u32::try_from(rect.bottom - rect.top).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: DWMWA_CLOAKED writes a DWORD into `cloaked`, whose size we pass.
    let result =
        unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_u32::<u32>()) };
    result.is_ok() && cloaked != 0
}

/// The foreground window, normalized to its top-level root.
#[must_use]
pub fn foreground_window() -> Option<Hwnd> {
    // SAFETY: no preconditions.
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return None;
    }
    let fg = from_hwnd(fg);
    Some(window_root(fg).unwrap_or(fg))
}

/// Shell surfaces that take focus without being "what you are looking at": Start, search, Alt-Tab, the
/// taskbar, the desktop, notification and quick-settings flyouts, menus. Focusing one must not hand a
/// display to it, or opening Start over a paused HDR game would flip the correction on.
#[must_use]
pub fn is_shell_transient(class: &str, exe: Option<&str>) -> bool {
    const CLASSES: &[&str] = &[
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Progman",
        "WorkerW",
        "XamlExplorerHostIslandWindow",
        "MultitaskingViewFrame",
        "TaskSwitcherWnd",
        "TaskSwitcherOverlayWnd",
        "ForegroundStaging",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "Xaml_WindowedPopupClass",
        "#32768", // popup menus
    ];
    // Hosts whose top-level CoreWindows are shell flyouts. Store apps live in ApplicationFrameWindow.
    const SHELL_HOSTS: &[&str] = &[
        "StartMenuExperienceHost.exe",
        "SearchHost.exe",
        "SearchApp.exe",
        "ShellExperienceHost.exe",
        "ShellHost.exe",
        "TextInputHost.exe",
        "LockApp.exe",
    ];
    CLASSES.contains(&class)
        || (class == "Windows.UI.Core.CoreWindow"
            && exe.is_some_and(|exe| SHELL_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(exe))))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub parent: Pid,
    pub exe: Box<str>,
}

/// A cached Toolhelp process list: executable names and parents without opening any process.
#[derive(Debug, Default)]
pub struct ProcessTable {
    entries: HashMap<Pid, Process>,
    taken: Option<Instant>,
}

impl ProcessTable {
    /// Entries older than this are refreshed on access.
    const MAX_AGE: Duration = Duration::from_secs(2);
    /// A miss refreshes the table, but at most this often (a dead PID must not cause a snapshot storm).
    const MISS_INTERVAL: Duration = Duration::from_millis(250);

    pub fn refresh(&mut self) -> windows::core::Result<()> {
        // SAFETY: no preconditions.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
        // SAFETY: the snapshot handle is ours to close.
        let snapshot = unsafe { Owned::new(snapshot) };
        let mut entry = PROCESSENTRY32W { dwSize: size_u32::<PROCESSENTRY32W>(), ..Default::default() };
        self.entries.clear();
        // SAFETY: `entry` is a PROCESSENTRY32W with dwSize set, as both calls require.
        let mut next = unsafe { Process32FirstW(*snapshot, &raw mut entry) };
        while next.is_ok() {
            self.entries.insert(
                Pid(entry.th32ProcessID),
                Process { parent: Pid(entry.th32ParentProcessID), exe: from_wide(&entry.szExeFile).into() },
            );
            // SAFETY: as above.
            next = unsafe { Process32NextW(*snapshot, &raw mut entry) };
        }
        self.taken = Some(Instant::now());
        Ok(())
    }

    #[must_use]
    pub fn get(&mut self, pid: Pid) -> Option<&Process> {
        let age = self.taken.map_or(Duration::MAX, |t| t.elapsed());
        if (age > Self::MAX_AGE || (!self.entries.contains_key(&pid) && age > Self::MISS_INTERVAL))
            && let Err(e) = self.refresh()
        {
            tracing::warn!("process snapshot failed: {e}");
        }
        self.entries.get(&pid)
    }

    #[must_use]
    pub fn children_of(&mut self, pid: Pid) -> Vec<Pid> {
        if self.get(pid).is_none() {
            return Vec::new();
        }
        self.entries.iter().filter(|(child, p)| p.parent == pid && **child != pid).map(|(c, _)| *c).collect()
    }

    /// Every running process whose executable is `exe` (case-insensitive), from a fresh snapshot.
    pub fn named(&mut self, exe: &str) -> windows::core::Result<Vec<Pid>> {
        self.refresh()?;
        Ok(self
            .entries
            .iter()
            .filter(|(_, p)| p.exe.eq_ignore_ascii_case(exe))
            .map(|(pid, _)| *pid)
            .collect())
    }
}

/// Every top-level window on the desktop, in Z order.
#[must_use]
pub fn top_level_windows() -> Vec<Hwnd> {
    unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
        let list = std::ptr::with_exposed_provenance_mut::<Vec<Hwnd>>(list.0.cast_unsigned());
        // SAFETY: `list` is the `Vec` passed below, alive and exclusively ours for the whole enumeration.
        unsafe { &mut *list }.push(from_hwnd(hwnd));
        TRUE
    }
    let mut list: Vec<Hwnd> = Vec::new();
    let param = LPARAM((&raw mut list).expose_provenance().cast_signed());
    // SAFETY: the callback only pushes into `list`, which outlives the synchronous call.
    let _ = unsafe { EnumWindows(Some(collect), param) };
    list
}

/// The live desktop as the resolver sees it. Single-threaded (owns a cached process table).
#[derive(Debug, Default)]
pub struct Win32Desktop {
    processes: RefCell<ProcessTable>,
}

impl Win32Desktop {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Executable file name of `pid` (`wow.exe`), from the process list.
    #[must_use]
    pub fn exe_name(&self, pid: Pid) -> Option<String> {
        self.processes.borrow_mut().get(pid).map(|p| p.exe.to_string())
    }

    /// Every running process whose executable is `exe` (case-insensitive).
    pub fn processes_named(&self, exe: &str) -> windows::core::Result<Vec<Pid>> {
        self.processes.borrow_mut().named(exe)
    }

    /// Whether `window`, owned by `pid`, is shell UI that must not take a display over.
    #[must_use]
    pub fn is_transient(&self, window: Hwnd, pid: Pid) -> bool {
        if pid.0 == std::process::id() {
            return true; // our own tray menu and windows
        }
        window_class(window).is_none_or(|class| is_shell_transient(&class, self.exe_name(pid).as_deref()))
    }
}

impl Desktop for Win32Desktop {
    fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd> {
        window_root(hwnd)
    }

    fn owner_of(&self, hwnd: Hwnd) -> Option<Pid> {
        window_owner(hwnd)
    }

    fn children_of(&self, pid: Pid) -> Vec<Pid> {
        self.processes.borrow_mut().children_of(pid)
    }

    fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)> {
        client_size(hwnd)
    }

    fn windows_of(&self, pid: Pid) -> Vec<Hwnd> {
        top_level_windows()
            .into_iter()
            .filter(|&hwnd| window_owner(hwnd) == Some(pid) && visible_monitor(hwnd).is_some())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_surfaces_are_transient_but_apps_are_not() {
        assert!(is_shell_transient("Shell_TrayWnd", Some("explorer.exe")));
        assert!(is_shell_transient("XamlExplorerHostIslandWindow", Some("explorer.exe")));
        assert!(is_shell_transient("Windows.UI.Core.CoreWindow", Some("StartMenuExperienceHost.exe")));
        assert!(is_shell_transient("Windows.UI.Core.CoreWindow", Some("searchhost.exe")));
        assert!(!is_shell_transient("Windows.UI.Core.CoreWindow", Some("SomeStoreGame.exe")));
        assert!(!is_shell_transient("CabinetWClass", Some("explorer.exe")));
        assert!(!is_shell_transient("UnrealWindow", Some("game.exe")));
    }

    #[test]
    fn process_table_sees_this_process() {
        let mut table = ProcessTable::default();
        let me = Pid(std::process::id());
        let entry = table.get(me).expect("own process in snapshot").clone();
        assert!(entry.exe.to_ascii_lowercase().ends_with(".exe"), "{entry:?}");
        assert!(table.children_of(entry.parent).contains(&me));
    }
}
