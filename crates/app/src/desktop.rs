//! Read-only window and process queries on the interactive desktop.
//!
//! Nothing here opens a handle to another process or touches its memory: window facts come from
//! user32/DWM, process names and parents from a Toolhelp snapshot (the system process list). That keeps
//! autogamma invisible to anti-cheat drivers that watch for handles opened on the game.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use autogamma_core::resolve::Desktop;
use autogamma_core::{Hwnd, Pid};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONULL, MonitorFromWindow};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GetAncestor, GetClassNameW, GetClientRect, GetForegroundWindow,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, Owned};

use crate::replica::Replica;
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
fn window_root(hwnd: Hwnd) -> Option<Hwnd> {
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

/// The class of top-level UWP windows: shell flyouts, or a Store app's when no frame hosts it.
const CORE_WINDOW: &str = "Windows.UI.Core.CoreWindow";

/// Shell surfaces that take focus without being "what you are looking at": Start, search, Alt-Tab, the
/// taskbar, the desktop, notification and quick-settings flyouts, menus. Focusing one must not hand a
/// display to it, or opening Start over a paused HDR game would flip the correction on.
///
/// `exe` names the window's executable. Only a [`CORE_WINDOW`] needs it, so only that asks.
fn is_shell_transient(class: &str, exe: impl FnOnce() -> Option<String>) -> bool {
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
        || (class == CORE_WINDOW
            && exe().is_some_and(|exe| SHELL_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(&exe))))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Process {
    parent: Pid,
    exe: Box<str>,
}

/// Where process lists come from: Toolhelp, or in tests a list the test writes.
trait ProcessList: fmt::Debug + Send {
    /// Replaces `into` with the processes running now. On failure `into` is left as it was.
    fn take(&mut self, into: &mut HashMap<Pid, Process>) -> windows::core::Result<()>;

    /// The time, by the clock that spaces the lists out.
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// The system's process list, from a Toolhelp snapshot: no process is opened.
#[derive(Debug)]
struct Toolhelp;

impl ProcessList for Toolhelp {
    fn take(&mut self, into: &mut HashMap<Pid, Process>) -> windows::core::Result<()> {
        // SAFETY: no preconditions.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
        // SAFETY: the snapshot handle is ours to close.
        let snapshot = unsafe { Owned::new(snapshot) };
        let mut entry = PROCESSENTRY32W { dwSize: size_u32::<PROCESSENTRY32W>(), ..Default::default() };
        into.clear();
        // SAFETY: `entry` is a PROCESSENTRY32W with dwSize set, as both calls require.
        let mut next = unsafe { Process32FirstW(*snapshot, &raw mut entry) };
        while next.is_ok() {
            into.insert(
                Pid(entry.th32ProcessID),
                Process { parent: Pid(entry.th32ParentProcessID), exe: from_wide(&entry.szExeFile).into() },
            );
            // SAFETY: as above.
            next = unsafe { Process32NextW(*snapshot, &raw mut entry) };
        }
        Ok(())
    }
}

/// A cached process list: executable names and parents without opening any process.
///
/// Taking the list costs some milliseconds (2.6 ms for 290 processes, measured on one PC), so it is
/// taken again only when an entry may be wrong or missing, not by age. A process's executable and
/// parent never change while it runs, so an entry can only go wrong once its process has exited and
/// Windows has given its id to another, and a relation can only be missing for a process that started
/// after the list was taken. So the list is taken again:
///
/// - on a lookup of an id it does not know;
/// - after a window comes to the front that was not in front at the last look
///   ([`Win32Desktop::front_window`]): it may be a new process's, under a reused id;
/// - after the replica heard of a process starting or exiting, or of a swapchain created
///   ([`Win32Desktop::follow_replica`]): the first sign of a new process presenting for a window,
///   such as a browser's GPU process restarted under a new id.
///
/// Whatever asks, no two lists are taken less than [`Self::MIN_INTERVAL`] apart. A request inside
/// that waits for the first lookup after it.
#[derive(Debug)]
struct ProcessTable {
    list: Box<dyn ProcessList>,
    entries: HashMap<Pid, Process>,
    /// When the list was last taken, or taking it last failed.
    taken: Option<Instant>,
    /// Something happened that the entries may not show yet: the next lookup takes the list again.
    stale: bool,
}

impl ProcessTable {
    /// The least time between two lists: a dead id asked about again and again, or a burst of
    /// swapchains created, must not cause a storm of snapshots.
    const MIN_INTERVAL: Duration = Duration::from_millis(250);

    fn new(list: Box<dyn ProcessList>) -> Self {
        Self { list, entries: HashMap::new(), taken: None, stale: false }
    }

    /// The entries may be wrong or missing one: the next lookup takes the list again.
    const fn invalidate(&mut self) {
        self.stale = true;
    }

    fn refresh(&mut self) -> windows::core::Result<()> {
        self.taken = Some(self.list.now());
        self.list.take(&mut self.entries)?;
        self.stale = false;
        Ok(())
    }

    fn get(&mut self, pid: Pid) -> Option<&Process> {
        let wanted = self.stale || !self.entries.contains_key(&pid);
        let now = self.list.now();
        let allowed = self.taken.is_none_or(|t| now.saturating_duration_since(t) >= Self::MIN_INTERVAL);
        if wanted
            && allowed
            && let Err(e) = self.refresh()
        {
            tracing::warn!("process snapshot failed: {e}");
        }
        self.entries.get(&pid)
    }

    fn children_of(&mut self, pid: Pid) -> Vec<Pid> {
        if self.get(pid).is_none() {
            return Vec::new();
        }
        self.entries.iter().filter(|(child, p)| p.parent == pid && **child != pid).map(|(c, _)| *c).collect()
    }

    /// Every running process whose executable is `exe` (case-insensitive), from a fresh snapshot.
    fn named(&mut self, exe: &str) -> windows::core::Result<Vec<Pid>> {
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
#[derive(Debug)]
pub struct Win32Desktop {
    processes: RefCell<ProcessTable>,
    /// The window in front and its owner at the last look.
    front: Cell<Option<(Hwnd, Pid)>>,
    /// [`Replica::process_changes`] when last followed.
    replica_changes: Cell<u64>,
}

impl Default for Win32Desktop {
    fn default() -> Self {
        Self::with_list(Box::new(Toolhelp))
    }
}

impl Win32Desktop {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_list(list: Box<dyn ProcessList>) -> Self {
        Self {
            processes: RefCell::new(ProcessTable::new(list)),
            front: Cell::new(None),
            replica_changes: Cell::new(0),
        }
    }

    /// Notes the window in front and the process that owns it. One that was not in front at the last
    /// look may belong to a process that started since the process list was taken, under an id the
    /// list knows by another name, so the next lookup takes the list again.
    pub fn front_window(&self, window: Hwnd, pid: Pid) {
        if self.front.replace(Some((window, pid))) != Some((window, pid)) {
            self.processes.borrow_mut().invalidate();
        }
    }

    /// Catches up with what `replica` has heard: after a snapshot, a process start or exit, or a
    /// swapchain created, the next lookup takes the process list again. Call before deciding on it.
    pub fn follow_replica(&self, replica: &Replica) {
        let changes = replica.process_changes();
        if self.replica_changes.replace(changes) != changes {
            self.processes.borrow_mut().invalidate();
        }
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
        window_class(window).is_none_or(|class| is_shell_transient(&class, || self.exe_name(pid)))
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

    /// The size of the window's client area in physical pixels, as swapchain sizes are: both
    /// executables are per-monitor DPI aware by their manifest (`app.manifest`), where a DPI-unaware
    /// process would get the size scaled to 96 DPI. `None` if the window is gone or has no client area
    /// (minimized).
    fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)> {
        let mut rect = RECT::default();
        // SAFETY: GetClientRect validates the handle and writes only to `rect`.
        unsafe { GetClientRect(to_hwnd(hwnd), &raw mut rect) }.ok()?;
        let width = u32::try_from(rect.right - rect.left).ok()?;
        let height = u32::try_from(rect.bottom - rect.top).ok()?;
        (width > 0 && height > 0).then_some((width, height))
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
    use std::sync::{Arc, Mutex, PoisonError};

    use autogamma_core::protocol::ServerMessage;
    use autogamma_core::resolve::{Evidence, MatchedBy, ResolveConfig, Target, Verdict, resolve};
    use autogamma_core::{
        ColorSpace, Format, MonoTime, Observation, PresentationMode, Stamped, SwapChainDesc, SwapChainKey,
    };

    use super::*;

    #[test]
    fn shell_surfaces_are_transient_but_apps_are_not() {
        let transient = |class: &str, exe: &str| is_shell_transient(class, || Some(exe.to_owned()));
        assert!(transient("Shell_TrayWnd", "explorer.exe"));
        assert!(transient("XamlExplorerHostIslandWindow", "explorer.exe"));
        assert!(transient(CORE_WINDOW, "StartMenuExperienceHost.exe"));
        assert!(transient(CORE_WINDOW, "searchhost.exe"));
        assert!(!transient(CORE_WINDOW, "SomeStoreGame.exe"));
        assert!(!transient("CabinetWClass", "explorer.exe"));
        assert!(!transient("UnrealWindow", "game.exe"));
    }

    #[test]
    fn only_a_core_window_needs_its_executable_looked_up() {
        let looked_up = Cell::new(0);
        let exe = || {
            looked_up.set(looked_up.get() + 1);
            Some("game.exe".to_owned())
        };
        for class in ["Shell_TrayWnd", "#32768", "UnrealWindow", "Chrome_WidgetWin_1", "CabinetWClass"] {
            is_shell_transient(class, exe);
        }
        assert_eq!(looked_up.get(), 0);
        assert!(!is_shell_transient(CORE_WINDOW, exe));
        assert_eq!(looked_up.get(), 1);
    }

    #[test]
    fn process_table_sees_this_process() {
        let mut table = ProcessTable::new(Box::new(Toolhelp));
        let me = Pid(std::process::id());
        let entry = table.get(me).expect("own process in snapshot").clone();
        assert!(entry.exe.to_ascii_lowercase().ends_with(".exe"), "{entry:?}");
        assert!(table.children_of(entry.parent).contains(&me));
    }

    /// What is running, by a clock the test moves, and how many lists were taken of it.
    #[derive(Debug)]
    struct Script {
        running: HashMap<Pid, Process>,
        now: Instant,
        lists: usize,
    }

    /// A process list the test writes, shared with the table that reads it.
    #[derive(Clone, Debug)]
    struct Scripted(Arc<Mutex<Script>>);

    impl ProcessList for Scripted {
        fn take(&mut self, into: &mut HashMap<Pid, Process>) -> windows::core::Result<()> {
            let mut script = self.script();
            script.lists += 1;
            into.clone_from(&script.running);
            Ok(())
        }

        fn now(&self) -> Instant {
            self.script().now
        }
    }

    impl Scripted {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(Script { running: HashMap::new(), now: Instant::now(), lists: 0 })))
        }

        fn script(&self) -> std::sync::MutexGuard<'_, Script> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// `pid` runs `exe`, started by `parent`: from now, or in place of the process that had the id.
        fn run(&self, pid: u32, parent: u32, exe: &str) {
            self.script().running.insert(Pid(pid), Process { parent: Pid(parent), exe: exe.into() });
        }

        fn wait(&self, time: Duration) {
            self.script().now += time;
        }

        fn lists(&self) -> usize {
            self.script().lists
        }

        fn desktop(&self) -> Win32Desktop {
            Win32Desktop::with_list(Box::new(self.clone()))
        }
    }

    const T: MonoTime = MonoTime::from_ticks(1_000_000_000);
    const EXPLORER: u32 = 1;
    const BROWSER: u32 = 10;
    const BROWSER_GPU: u32 = 11;
    const BROWSER_WINDOW: Hwnd = Hwnd(0x100);
    const GAME: u32 = 20;
    const GAME_WINDOW: Hwnd = Hwnd(0x200);

    /// The rest of the desktop as the resolver sees it: one window in front, filling a 1080p display.
    struct InFront<'a> {
        desktop: &'a Win32Desktop,
        window: Hwnd,
        pid: Pid,
    }

    impl Desktop for InFront<'_> {
        fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd> {
            Some(hwnd)
        }
        fn owner_of(&self, hwnd: Hwnd) -> Option<Pid> {
            (hwnd == self.window).then_some(self.pid)
        }
        fn children_of(&self, pid: Pid) -> Vec<Pid> {
            self.desktop.children_of(pid)
        }
        fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)> {
            (hwnd == self.window).then_some((1920, 1080))
        }
        fn windows_of(&self, pid: Pid) -> Vec<Hwnd> {
            if pid == self.pid { vec![self.window] } else { Vec::new() }
        }
    }

    /// What an evaluation asks of the process list about the window in front: whether it is shell UI
    /// would ask only for a `CoreWindow`, then what it presents, and its executable for the policy.
    fn evaluate(desktop: &Win32Desktop, replica: &Replica, window: Hwnd, pid: u32) -> (Verdict, String) {
        let pid = Pid(pid);
        desktop.follow_replica(replica);
        desktop.front_window(window, pid);
        let target = Target { window, pid };
        let view = InFront { desktop, window, pid };
        let verdict = resolve(replica.state(), replica.video(), target, T, &view, &ResolveConfig::default());
        (verdict, desktop.exe_name(pid).unwrap_or_default())
    }

    fn event(replica: &mut Replica, observation: Observation) {
        replica.apply(ServerMessage::Event(Stamped::new(T, observation)), |_| None);
    }

    /// A swapchain of 1920x1080, bound to `hwnd` or (`None`) a browser's composition swapchain.
    fn create(replica: &mut Replica, pid: u32, hwnd: Option<Hwnd>, format: Format) -> SwapChainKey {
        let key = SwapChainKey::new(pid, 0xA);
        let desc = SwapChainDesc { hwnd, format, width: 1920, height: 1080, swap_effect: 4, flags: 0 };
        event(replica, Observation::SwapChainCreated { key, desc, rundown: false });
        key
    }

    fn synced_replica() -> Replica {
        let mut replica = Replica::new();
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        replica
    }

    #[test]
    fn evaluations_take_no_list_while_nothing_changes() {
        let processes = Scripted::new();
        processes.run(EXPLORER, 0, "explorer.exe");
        processes.run(GAME, EXPLORER, "game.exe");
        processes.run(BROWSER, EXPLORER, "browser.exe");
        processes.run(BROWSER_GPU, BROWSER, "browser.exe");
        let desktop = processes.desktop();
        let mut replica = synced_replica();
        let game = create(&mut replica, GAME, Some(GAME_WINDOW), Format::R10G10B10A2_UNORM);
        event(&mut replica, Observation::ColorSpaceSet { key: game, color_space: ColorSpace(12) });
        let page = create(&mut replica, BROWSER_GPU, None, Format::R16G16B16A16_FLOAT);
        let (verdict, exe) = evaluate(&desktop, &replica, GAME_WINDOW, GAME);
        assert_eq!((verdict.mode, exe.as_str()), (PresentationMode::Hdr10, "game.exe"));
        assert_eq!(processes.lists(), 1);

        // An hour of a game in front, evaluated every second as the heartbeat does, presenting all along.
        for _ in 0..3_600 {
            processes.wait(Duration::from_secs(1));
            event(&mut replica, Observation::Presented { key: game });
            let (verdict, exe) = evaluate(&desktop, &replica, GAME_WINDOW, GAME);
            assert_eq!((verdict.mode, exe.as_str()), (PresentationMode::Hdr10, "game.exe"));
        }
        assert_eq!(processes.lists(), 1, "no list by age");

        // Then a browser playing a video, whose page its GPU process presents: one list for the window
        // coming to the front, and none while the video plays.
        processes.wait(Duration::from_secs(1));
        evaluate(&desktop, &replica, BROWSER_WINDOW, BROWSER);
        assert_eq!(processes.lists(), 2);
        for _ in 0..3_600 {
            processes.wait(Duration::from_secs(1));
            event(&mut replica, Observation::Presented { key: page });
            let (verdict, exe) = evaluate(&desktop, &replica, BROWSER_WINDOW, BROWSER);
            assert_eq!((verdict.mode, exe.as_str()), (PresentationMode::WideColor, "browser.exe"));
        }
        assert_eq!(processes.lists(), 2);
    }

    #[test]
    fn a_window_in_front_under_a_reused_id_gets_its_own_name() {
        let processes = Scripted::new();
        processes.run(EXPLORER, 0, "explorer.exe");
        processes.run(GAME, EXPLORER, "game.exe");
        let desktop = processes.desktop();
        let replica = synced_replica();
        assert_eq!(evaluate(&desktop, &replica, GAME_WINDOW, GAME).1, "game.exe");

        // The game exits, unseen by the service (it held nothing of it), and its id goes to a new
        // process whose window comes to the front.
        processes.run(GAME, EXPLORER, "editor.exe");
        processes.wait(Duration::from_secs(5));
        assert_eq!(evaluate(&desktop, &replica, Hwnd(0x300), GAME).1, "editor.exe");
        assert_eq!(processes.lists(), 2);
        processes.wait(Duration::from_secs(5));
        assert_eq!(evaluate(&desktop, &replica, Hwnd(0x300), GAME).1, "editor.exe");
        assert_eq!(processes.lists(), 2, "the same window in front again");
    }

    #[test]
    fn a_change_inside_the_least_interval_is_seen_at_the_first_lookup_after_it() {
        let processes = Scripted::new();
        processes.run(GAME, EXPLORER, "game.exe");
        let desktop = processes.desktop();
        let replica = synced_replica();
        assert_eq!(evaluate(&desktop, &replica, GAME_WINDOW, GAME).1, "game.exe");
        processes.run(GAME, EXPLORER, "editor.exe");
        processes.wait(Duration::from_millis(100));
        assert_eq!(evaluate(&desktop, &replica, Hwnd(0x300), GAME).1, "game.exe", "too soon");
        processes.wait(ProcessTable::MIN_INTERVAL);
        assert_eq!(desktop.exe_name(Pid(GAME)).as_deref(), Some("editor.exe"));
        assert_eq!(processes.lists(), 2);
    }

    #[test]
    fn an_unknown_id_takes_a_list_at_most_every_least_interval() {
        let processes = Scripted::new();
        let desktop = processes.desktop();
        for _ in 0..100 {
            assert_eq!(desktop.exe_name(Pid(99)), None);
        }
        assert_eq!(processes.lists(), 1);
        processes.wait(ProcessTable::MIN_INTERVAL);
        processes.run(99, EXPLORER, "new.exe");
        assert_eq!(desktop.exe_name(Pid(99)).as_deref(), Some("new.exe"));
        assert_eq!(processes.lists(), 2);
    }

    #[test]
    fn a_child_process_started_after_the_list_is_found_once_it_creates_a_swapchain() {
        let processes = Scripted::new();
        processes.run(EXPLORER, 0, "explorer.exe");
        processes.run(BROWSER, EXPLORER, "browser.exe");
        let desktop = processes.desktop();
        let mut replica = synced_replica();
        assert_eq!(evaluate(&desktop, &replica, BROWSER_WINDOW, BROWSER).0.mode, PresentationMode::Unknown);
        assert_eq!(processes.lists(), 1);

        // The browser starts its GPU process. The service holds nothing of it yet, so says nothing.
        processes.run(BROWSER_GPU, BROWSER, "browser.exe");
        processes.wait(Duration::from_secs(1));
        assert_eq!(evaluate(&desktop, &replica, BROWSER_WINDOW, BROWSER).0.mode, PresentationMode::Unknown);
        assert_eq!(processes.lists(), 1, "nothing of it to find yet");

        // Its page swapchain is the first sign of it.
        create(&mut replica, BROWSER_GPU, None, Format::R16G16B16A16_FLOAT);
        processes.wait(Duration::from_secs(1));
        let (verdict, _) = evaluate(&desktop, &replica, BROWSER_WINDOW, BROWSER);
        assert_eq!(verdict.mode, PresentationMode::WideColor, "{verdict}");
        assert!(matches!(verdict.evidence, Evidence::Dxgi { matched_by: MatchedBy::ChildProcess, .. }));
        assert_eq!(processes.lists(), 2);
    }
}
