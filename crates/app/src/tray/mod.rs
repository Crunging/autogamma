//! The tray app: decides and applies corrections in the user's session.
//!
//! One UI thread owns everything (window, controller, gamma ramps). The service link runs on its own
//! thread and only touches the shared replica. Decisions re-run when the presentation state changes,
//! when focus moves (an out-of-context `WinEvent` hook: no injection), when a debounce deadline passes,
//! and once a second as a heartbeat. Slow work (the elevated helper, update checks and downloads) runs
//! on worker threads that report back through a channel.

mod icon;
mod link;
mod menu;
mod outage;
mod updates;

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::Context as _;
use autogamma_core::PresentationMode;
use autogamma_core::policy::{Correction, Reason};
use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetSystemMetricsForDpi,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_OBJECT_CLOAKED,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND, FindWindowW, GetMessageW, HICON, IDOK, KillTimer, MB_ICONERROR, MB_ICONWARNING,
    MB_OK, MB_OKCANCEL, MSG, MessageBoxW, PBT_APMRESUMEAUTOMATIC, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON, SW_SHOWNORMAL, SetTimer, TranslateMessage,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_ENDSESSION, WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPED, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT,
    WTS_SESSION_UNLOCK,
};
use windows::core::{HSTRING, Owned, PCWSTR, w};

use self::icon::{Glyph, IconSpec};
use self::link::{LinkStatus, Notify, Shared};
use self::menu::{Command, MenuState};
use self::outage::Outage;
use self::updates::{UpdateDone, Updates};
use crate::config::{self, Config, ConfigFile};
use crate::controller::{Assessment, Controller, ControllerConfig};
use crate::corrector::Corrector;
use crate::desktop::Win32Desktop;
use crate::install::{self, autostart};
use crate::live::LiveEnvironment;
use crate::replica;
use crate::win::{copy_wide, size_u32};

const CLASS_NAME: PCWSTR = w!("autogamma.tray");
const MUTEX_NAME: PCWSTR = w!("Local\\autogamma.tray");

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_STATE: u32 = WM_APP + 2;
const WM_APP_LINK: u32 = WM_APP + 3;
const WM_APP_FOCUS: u32 = WM_APP + 4;
/// A worker thread finished: drain [`App::done`].
const WM_APP_WORK_DONE: u32 = WM_APP + 5;
const WM_APP_ANOTHER_INSTANCE: u32 = WM_APP + 6;

const TIMER_HEARTBEAT: usize = 1;
const TIMER_DEADLINE: usize = 2;
const TIMER_DISPLAYS: usize = 3;

const TRAY_ID: u32 = 1;
/// `NIN_SELECT | NINF_KEY`: the icon was activated from the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 0x1;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}
/// Our window, for the `WinEvent` callback (which carries no context).
static WINDOW: AtomicUsize = AtomicUsize::new(0);
static FOCUS_POSTED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicUsize = AtomicUsize::new(0);

/// Runs the tray until the user exits. Returns the process exit code. `after_update`: started by the
/// previous version once it installed this one.
pub fn run(after_update: bool) -> anyhow::Result<i32> {
    // SAFETY: called before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let Some(mutex) = claim_instance()? else {
        // SAFETY: valid class name.
        if let Ok(other) = unsafe { FindWindowW(CLASS_NAME, None) } {
            // SAFETY: the other instance's window gets a message it understands.
            let _ = unsafe { PostMessageW(Some(other), WM_APP_ANOTHER_INSTANCE, WPARAM(0), LPARAM(0)) };
        }
        return Ok(0);
    };

    let hwnd = create_window()?;
    WINDOW.store(hwnd.0.expose_provenance(), Ordering::Relaxed);
    // SAFETY: a valid message name.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.store(taskbar_created as usize, Ordering::Relaxed);

    let app = App::new(hwnd, mutex);
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    with_app(|app| app.start(after_update));

    let mut msg = MSG::default();
    let code = loop {
        // SAFETY: the standard message loop, on the thread that owns the window.
        match unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 {
            0 => break i32::try_from(msg.wParam.0).unwrap_or(0),
            // An error, not a message: retrying would spin forever.
            -1 => {
                tracing::error!("message loop failed: {}", windows::core::Error::from_thread());
                break 1;
            }
            _ => {
                // SAFETY: `msg` was filled by GetMessageW.
                let _ = unsafe { TranslateMessage(&raw const msg) };
                // SAFETY: as above.
                unsafe { DispatchMessageW(&raw const msg) };
            }
        }
    };
    APP.with(|cell| cell.borrow_mut().take());
    Ok(code)
}

fn create_window() -> anyhow::Result<HWND> {
    // SAFETY: the module handle of this executable.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    let class = WNDCLASSEXW {
        cbSize: size_u32::<WNDCLASSEXW>(),
        lpfnWndProc: Some(wndproc),
        hInstance: instance,
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialized.
    if unsafe { RegisterClassExW(&raw const class) } == 0 {
        anyhow::bail!("registering the window class: {}", windows::core::Error::from_thread());
    }
    // A hidden top-level window (not message-only: it must receive TaskbarCreated and power
    // broadcasts). Tool window, so it never shows in Alt-Tab.
    // SAFETY: the class is registered; all pointers are valid for the call.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS_NAME,
            w!("autogamma"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }?;
    Ok(hwnd)
}

/// Runs `f` on the app unless it is already borrowed further up this thread's stack (a modal loop
/// such as a menu or message box dispatching messages); the heartbeat catches up on anything skipped.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut app| app.as_mut().map(f)))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        // SAFETY: no preconditions.
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    match with_app(|app| app.handle(msg, wparam, lparam)) {
        Some(Some(result)) => result,
        // SAFETY: forwarding the message we received.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // Only whole windows (OBJID_WINDOW) matter; cloak events also fire for child objects.
    if id_object != 0 || hwnd.is_invalid() {
        return;
    }
    if !FOCUS_POSTED.swap(true, Ordering::AcqRel) {
        let window = HWND(std::ptr::with_exposed_provenance_mut(WINDOW.load(Ordering::Relaxed)));
        // SAFETY: posting to our own window.
        let _ = unsafe { PostMessageW(Some(window), WM_APP_FOCUS, WPARAM(0), LPARAM(0)) };
    }
}

/// What the elevated helper (this executable, run as administrator) is asked to do.
#[derive(Debug)]
enum HelperTask {
    /// A first-time install also turns on Start with Windows.
    Install {
        first_install: bool,
    },
    Uninstall,
    /// Install the release staged in `dir`.
    Update {
        dir: PathBuf,
    },
}

impl HelperTask {
    fn arguments(&self) -> String {
        match self {
            Self::Install { .. } => "install".to_owned(),
            Self::Uninstall => "uninstall".to_owned(),
            // Windows paths cannot contain quotes, and `dir` does not end in a backslash.
            Self::Update { dir } => format!("update \"{}\"", dir.display()),
        }
    }
}

#[derive(Debug)]
enum HelperOutcome {
    Exited(u32),
    /// The user said no to the UAC prompt.
    Declined,
    FailedToRun(String),
}

impl HelperOutcome {
    /// What went wrong, for the user; `None` on success or when declined.
    fn failure(&self) -> Option<String> {
        match self {
            Self::Exited(0) | Self::Declined => None,
            Self::Exited(_) => {
                Some(install::last_helper_error().unwrap_or_else(|| "See the log folder.".into()))
            }
            Self::FailedToRun(e) => Some(e.clone()),
        }
    }
}

/// A worker thread's result.
#[derive(Debug)]
enum Done {
    Helper(HelperOutcome),
    Update(UpdateDone),
}

struct App {
    hwnd: HWND,
    /// Held while running so a second launch finds us; released to hand over to an installed copy.
    instance_mutex: Option<Owned<HANDLE>>,
    shared: Arc<Shared>,
    /// The service link's thread, for cancelling a read the service never answers.
    link_thread: Option<JoinHandle<()>>,
    status: LinkStatus,
    desktop: Win32Desktop,
    displays: Vec<Display>,
    managed: Vec<DisplayId>,
    controller: Controller<DisplayId>,
    corrector: Corrector,
    config_file: Option<ConfigFile>,
    config: Config,
    assessments: Vec<Assessment<DisplayId>>,
    icon: Option<(IconSpec, Owned<HICON>)>,
    icon_added: bool,
    tooltip: String,
    hooks: Vec<Owned<HWINEVENTHOOK>>,
    /// Worker threads report here, then post `WM_APP_WORK_DONE`. Drained on that message and on the
    /// heartbeat, so a result posted while a modal loop held the app is never lost.
    done: (Sender<Done>, Receiver<Done>),
    /// The elevated helper's task, while it runs.
    helper: Option<HelperTask>,
    updates: Updates,
    setup_hint_shown: bool,
    beats: u64,
    outage: Outage,
}

impl App {
    fn new(hwnd: HWND, instance: Owned<HANDLE>) -> Self {
        let (config_file, config) = match ConfigFile::user() {
            Ok(mut file) => {
                let config = file.load().unwrap_or_else(|e| {
                    tracing::error!("{e}; using defaults until it is fixed");
                    Config::default()
                });
                (Some(file), config)
            }
            Err(e) => {
                tracing::error!("no config location: {e}");
                (None, Config::default())
            }
        };
        let displays = active_displays().unwrap_or_else(|e| {
            tracing::error!("enumerating displays: {e}");
            Vec::new()
        });
        let managed = config.managed_ids(&displays);
        Self {
            hwnd,
            instance_mutex: Some(instance),
            shared: Shared::new(),
            link_thread: None,
            status: LinkStatus::Connecting,
            desktop: Win32Desktop::new(),
            corrector: Corrector::new(config.gamma.into()),
            displays,
            managed,
            controller: Controller::new(ControllerConfig::default()),
            config_file,
            config,
            assessments: Vec::new(),
            icon: None,
            icon_added: false,
            tooltip: String::new(),
            hooks: Vec::new(),
            done: mpsc::channel(),
            helper: None,
            updates: Updates::new(),
            setup_hint_shown: false,
            beats: 0,
            outage: Outage::default(),
        }
    }

    fn start(&mut self, after_update: bool) {
        tracing::info!(version = crate::VERSION, after_update, displays = ?self.managed, "tray starting");
        let notify = Notify {
            hwnd: self.hwnd.0.expose_provenance(),
            state_changed: WM_APP_STATE,
            status_changed: WM_APP_LINK,
        };
        match link::spawn(Arc::clone(&self.shared), notify) {
            Ok(thread) => self.link_thread = Some(thread),
            Err(e) => tracing::error!("starting the service link: {e}"),
        }
        self.install_hooks();
        if self.config.paused {
            // Paused means untouched: clear anything a previous run (or another tool) left behind.
            self.release_managed();
        }
        // SAFETY: our window; session notifications are unregistered automatically when it is destroyed.
        if let Err(e) = unsafe { WTSRegisterSessionNotification(self.hwnd, NOTIFY_FOR_THIS_SESSION) } {
            tracing::warn!("session notifications unavailable: {e}");
        }
        // SAFETY: our window; no callback (WM_TIMER is delivered to the window procedure).
        unsafe { SetTimer(Some(self.hwnd), TIMER_HEARTBEAT, 1_000, None) };
        self.refresh_shell_icon();
        if after_update {
            self.balloon(
                "autogamma is up to date",
                &format!("Now running version {}.", crate::VERSION),
                false,
            );
        }
    }

    fn install_hooks(&mut self) {
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        for (min, max) in ranges {
            // Out-of-context: events are marshalled to this thread; nothing is loaded into other
            // processes, so games and their anti-cheat never see us.
            // SAFETY: `on_win_event` lives for the whole process.
            let hook = unsafe {
                SetWinEventHook(
                    min,
                    max,
                    None,
                    Some(on_win_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.is_invalid() {
                tracing::warn!(min, max, "SetWinEventHook failed");
            } else {
                // SAFETY: a fresh hook we own (unhooked on drop).
                self.hooks.push(unsafe { Owned::new(hook) });
            }
        }
    }

    /// `Some(result)` when handled; `None` to fall through to `DefWindowProcW`.
    fn handle(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_APP_TRAY => {
                // NOTIFYICON_VERSION_4: the event is in the low word of lParam.
                let event = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
                if [WM_CONTEXTMENU, NIN_SELECT, NIN_KEYSELECT, NIN_BALLOONUSERCLICK].contains(&event) {
                    self.show_menu();
                }
            }
            WM_APP_STATE => {
                self.shared.state_seen();
                self.evaluate();
            }
            WM_APP_FOCUS => {
                FOCUS_POSTED.store(false, Ordering::Release);
                self.evaluate();
            }
            WM_APP_LINK => self.on_link_status(),
            WM_APP_WORK_DONE => self.drain_work(),
            WM_APP_ANOTHER_INSTANCE => {
                self.balloon("autogamma is already running", "It lives in the notification area.", false);
            }
            WM_TIMER => match wparam.0 {
                TIMER_HEARTBEAT => self.heartbeat(),
                // Win32 timers repeat; `evaluate` re-arms this one when another deadline is due.
                TIMER_DEADLINE => {
                    self.kill_timer(TIMER_DEADLINE);
                    self.evaluate();
                }
                TIMER_DISPLAYS => {
                    self.kill_timer(TIMER_DISPLAYS);
                    self.refresh_displays(false);
                }
                _ => return None,
            },
            // Topology, resolution, HDR toggles and SDR white level changes: let them settle first.
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => self.schedule_display_refresh(),
            WM_POWERBROADCAST => {
                if wparam.0 == PBT_APMRESUMEAUTOMATIC as usize {
                    tracing::info!("resumed from sleep");
                    self.schedule_display_refresh();
                }
                return None;
            }
            WM_WTSSESSION_CHANGE => {
                let event = u32::try_from(wparam.0).unwrap_or(0);
                if [WTS_SESSION_UNLOCK, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT].contains(&event) {
                    self.schedule_display_refresh();
                }
            }
            // `taskkill` without /F, or anything else asking us to close: leave cleanly.
            WM_CLOSE => self.exit(),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    self.shutdown();
                }
                return Some(LRESULT(0));
            }
            m if m as usize == TASKBAR_CREATED.load(Ordering::Relaxed) && m != 0 => {
                // Explorer restarted (or the DPI changed): the icon is gone and may need a new size.
                self.icon_added = false;
                self.icon = None;
                self.refresh_shell_icon();
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    // ---- deciding ---------------------------------------------------------------------------

    fn evaluate(&mut self) {
        let now = autogamma_etw::now();
        let replica = self.shared.replica();
        if !replica.synced() {
            drop(replica);
            if self.outage.should_release(Instant::now(), outage::GRACE) {
                self.release_for_outage();
            }
            self.assessments.clear();
            self.refresh_shell_icon();
            return;
        }
        self.outage.end();
        let env = LiveEnvironment { desktop: &self.desktop, displays: &self.displays };
        let assessments =
            self.controller.tick(&env, replica.state(), &self.config.policy, &self.managed, now);
        drop(replica);

        if !self.config.paused {
            for a in assessments.iter().filter(|a| a.changed) {
                self.apply(a);
            }
        }
        self.assessments = assessments;

        match self.controller.next_deadline() {
            Some(deadline) => {
                let wait = deadline.saturating_since(now).as_millis().clamp(1, 10_000);
                // SAFETY: our window.
                unsafe { SetTimer(Some(self.hwnd), TIMER_DEADLINE, u32::try_from(wait).unwrap_or(1), None) };
            }
            None => self.kill_timer(TIMER_DEADLINE),
        }
        self.refresh_shell_icon();
    }

    fn apply(&mut self, a: &Assessment<DisplayId>) {
        let (Some(stable), Some(screen)) = (&a.stable, self.displays.iter().find(|d| d.id == a.display))
        else {
            return;
        };
        let correction = stable.decision.correction;
        match self.corrector.apply(screen, correction) {
            Ok(()) => tracing::info!(
                display = screen.friendly_name,
                app = stable.exe.as_deref().unwrap_or("-"),
                mode = %stable.mode,
                %correction,
                reason = stable.decision.reason.label(),
                "applied",
            ),
            Err(e) => {
                tracing::warn!(display = screen.friendly_name, "applying {correction}: {e}");
                self.controller.reissue(&a.display);
            }
        }
    }

    fn heartbeat(&mut self) {
        self.beats += 1;
        // Catch up on link-status messages a modal loop may have swallowed.
        self.on_link_status();
        // A state message dropped during a modal loop must not wedge the coalescing flag.
        self.shared.state_seen();
        self.unstick_link();
        FOCUS_POSTED.store(false, Ordering::Release);
        if self.beats.is_multiple_of(2) {
            self.refresh_displays(false);
            self.reload_config_if_changed();
        }
        if self.beats.is_multiple_of(replica::PRUNE_INTERVAL.as_secs()) {
            self.shared.replica().prune(autogamma_etw::now(), replica::live_window);
        }
        // Also while paused or disconnected: nothing is guarded then, but a correction whose removal
        // failed is retried until it is gone.
        let restored = self.corrector.verify_and_restore();
        if restored > 0 {
            tracing::info!(restored, "re-applied gamma ramps something else overwrote");
        }
        self.drain_work();
        self.update_tick();
        self.evaluate();
    }

    /// Drops a connection the service stopped talking on (it hung), so the link reconnects and the
    /// outage fallback can run meanwhile. Closing the pipe would not be enough: the link thread is
    /// blocked reading it.
    fn unstick_link(&self) {
        if let Some(thread) = &self.link_thread
            && self.shared.gone_silent(Instant::now())
        {
            tracing::warn!("no word from the service for {}s; reconnecting", link::SILENCE_LIMIT.as_secs());
            // SAFETY: the handle belongs to the link thread, which runs for the life of the process.
            if let Err(e) = unsafe { CancelSynchronousIo(HANDLE(thread.as_raw_handle())) } {
                tracing::warn!("cancelling the service read: {e}");
            }
        }
    }

    fn schedule_display_refresh(&self) {
        // SAFETY: our window.
        unsafe { SetTimer(Some(self.hwnd), TIMER_DISPLAYS, 500, None) };
    }

    /// Re-reads the displays and, if they changed (or `force`, after a settings change), recomputes which
    /// ones are managed.
    fn refresh_displays(&mut self, force: bool) {
        let fresh = match active_displays() {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::warn!("enumerating displays: {e}");
                return;
            }
        };
        if !force && fresh == self.displays {
            return;
        }
        let managed = self.config.managed_ids(&fresh);
        tracing::info!(?managed, "displays changed");
        // Displays leaving management (HDR switched off, excluded) go back to identity: a PQ-domain
        // ramp would wreck an SDR signal.
        for id in self.managed.iter().filter(|id| !managed.contains(id)) {
            if let Some(screen) = fresh.iter().find(|d| d.id == *id)
                && let Err(e) = self.corrector.release(screen)
            {
                tracing::warn!(display = screen.friendly_name, "restoring identity: {e}");
            }
        }
        self.corrector.update_displays(&fresh);
        self.displays = fresh;
        self.managed = managed;
        self.controller.reissue_all();
        self.evaluate();
    }

    // ---- settings ---------------------------------------------------------------------------

    fn reload_config_if_changed(&mut self) {
        let Some(file) = &mut self.config_file else { return };
        if !file.changed_on_disk() {
            return;
        }
        match file.load() {
            Ok(config) => {
                tracing::info!("settings file changed; reloading");
                self.set_config(config);
            }
            Err(e) => {
                tracing::error!("{e}");
                self.balloon("autogamma settings not applied", &e.to_string(), true);
            }
        }
    }

    /// Switches to `config`, re-applying whatever it changes.
    fn set_config(&mut self, config: Config) {
        let old = std::mem::replace(&mut self.config, config);
        if old.gamma != self.config.gamma {
            self.corrector.set_target(self.config.gamma.into());
        }
        if old.exclude_displays != self.config.exclude_displays {
            self.refresh_displays(true);
        }
        if self.config.paused && !old.paused {
            self.release_managed();
        }
        if old.check_for_updates != self.config.check_for_updates {
            self.update_checks_changed();
        }
        self.controller.reissue_all();
        self.evaluate();
    }

    fn update_config(&mut self, change: impl FnOnce(&mut Config)) {
        let mut config = self.config.clone();
        change(&mut config);
        if let Some(file) = &mut self.config_file
            && let Err(e) = file.save(&config)
        {
            tracing::error!("{e}");
            self.balloon("Could not save settings", &e.to_string(), true);
        }
        self.set_config(config);
    }

    // ---- menu -------------------------------------------------------------------------------

    fn show_menu(&mut self) {
        let entries = menu::build(&self.menu_state());
        if let Some(command) = menu::show(self.hwnd, &entries) {
            self.run_command(command);
        }
    }

    fn menu_state(&self) -> MenuState {
        let mut apps: Vec<(String, Option<Correction>)> = Vec::new();
        for a in &self.assessments {
            if let Some(exe) = a.stable.as_ref().and_then(|s| s.exe.clone())
                && !apps.iter().any(|(e, _)| e.eq_ignore_ascii_case(&exe))
            {
                let current = self.config.policy.app_override(&exe);
                apps.push((exe, current));
            }
        }
        MenuState {
            status_lines: self.status_lines(),
            apps,
            paused: self.config.paused,
            gamma: self.config.gamma,
            auto_hdr: self.config.policy.auto_hdr,
            browser_hdr: self.config.policy.browser_hdr,
            autostart: autostart::is_enabled(),
            service_installed: !matches!(self.status, LinkStatus::NotInstalled),
            service_healthy: self.status.is_connected() || matches!(self.status, LinkStatus::Connecting),
            updates: self.update_view(),
        }
    }

    fn run_command(&mut self, command: Command) {
        match command {
            Command::TogglePause => self.update_config(|c| c.paused = !c.paused),
            Command::SetGamma(gamma) => self.update_config(|c| c.gamma = gamma),
            Command::ToggleAutoHdr => self.update_config(|c| c.policy.auto_hdr = c.policy.auto_hdr.toggled()),
            Command::ToggleBrowserHdr => {
                self.update_config(|c| c.policy.browser_hdr = c.policy.browser_hdr.toggled());
            }
            Command::AppOverride { exe, correction } => {
                self.update_config(|c| c.policy.set_app_override(&exe, correction));
            }
            Command::ToggleAutostart => {
                let result = if autostart::is_enabled() {
                    autostart::disable()
                } else {
                    std::env::current_exe().map_err(Into::into).and_then(|exe| autostart::enable(&exe))
                };
                if let Err(e) = result {
                    self.balloon("Could not change Start with Windows", &e.to_string(), true);
                }
            }
            Command::OpenConfig => self.open_config(),
            Command::OpenLogs => {
                if let Ok(dir) = config::user_log_dir() {
                    shell_open(&dir);
                }
            }
            Command::SetupService => {
                let first_install = self.status == LinkStatus::NotInstalled;
                self.start_helper(HelperTask::Install { first_install });
            }
            Command::RemoveService => {
                let text = "Remove the autogamma background service?\n\nWithout it autogamma cannot tell HDR from \
                            SDR apps, so the tray app will exit and gamma returns to normal.";
                if message_box(self.hwnd, text, MB_OKCANCEL | MB_ICONWARNING) == IDOK.0 {
                    self.start_helper(HelperTask::Uninstall);
                }
            }
            Command::InstallUpdate => self.install_update(),
            Command::CheckForUpdates => self.check_for_update(true),
            Command::ToggleUpdateChecks => self.update_config(|c| c.check_for_updates = !c.check_for_updates),
            Command::ShowReleaseNotes => {
                shell_open(self.release_notes_url());
            }
            Command::Exit => self.exit(),
        }
    }

    fn open_config(&mut self) {
        let Some(file) = &mut self.config_file else { return };
        if !file.path().exists()
            && let Err(e) = file.save(&self.config)
        {
            tracing::error!("{e}");
            return;
        }
        let path = file.path().to_owned();
        // Prefer the user's editor for .toml; most systems have none registered, so fall back to Notepad.
        if !shell_open(&path) {
            let notepad = HSTRING::from("notepad.exe");
            let arg = HSTRING::from(path.as_os_str());
            // SAFETY: valid strings.
            unsafe { ShellExecuteW(None, w!("open"), &notepad, &arg, None, SW_SHOWNORMAL) };
        }
    }

    // ---- background work --------------------------------------------------------------------

    /// Runs `work` on a worker thread; its result arrives through [`Self::drain_work`]. False if the
    /// thread could not start.
    fn spawn_work(&self, name: &str, work: impl FnOnce() -> Done + Send + 'static) -> bool {
        let sender = self.done.0.clone();
        let hwnd = self.hwnd.0.expose_provenance();
        let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
            let _ = sender.send(work());
            let window = HWND(std::ptr::with_exposed_provenance_mut(hwnd));
            // SAFETY: posting to our own window (a no-op if it is gone).
            let _ = unsafe { PostMessageW(Some(window), WM_APP_WORK_DONE, WPARAM(0), LPARAM(0)) };
        });
        if let Err(e) = &spawned {
            tracing::error!("starting the {name} thread: {e}");
        }
        spawned.is_ok()
    }

    fn drain_work(&mut self) {
        while let Ok(done) = self.done.1.try_recv() {
            match done {
                Done::Helper(outcome) => self.on_helper_done(&outcome),
                Done::Update(done) => self.on_update_done(done),
            }
        }
    }

    // ---- service setup ----------------------------------------------------------------------

    /// Runs the elevated helper for `task` (UAC prompt). False if one is already running.
    fn start_helper(&mut self, task: HelperTask) -> bool {
        if self.helper.is_some() {
            return false;
        }
        let arguments = task.arguments();
        let started = self.spawn_work("elevated-helper", move || {
            Done::Helper(match install::run_elevated(&arguments) {
                Ok(Some(code)) => HelperOutcome::Exited(code),
                Ok(None) => HelperOutcome::Declined,
                Err(e) => {
                    tracing::error!("running the elevated helper: {e:#}");
                    HelperOutcome::FailedToRun(format!("{e:#}"))
                }
            })
        });
        if started {
            self.helper = Some(task);
        }
        started
    }

    fn on_helper_done(&mut self, outcome: &HelperOutcome) {
        let Some(task) = self.helper.take() else { return };
        tracing::info!(?task, ?outcome, "elevated helper finished");
        match (task, outcome) {
            (HelperTask::Update { .. }, _) => self.on_update_installed(outcome),
            (_, HelperOutcome::Declined) => {}
            (HelperTask::Uninstall, HelperOutcome::Exited(0)) => {
                // Without the service there is nothing to decide with: leave cleanly.
                let _ = autostart::disable();
                self.exit();
            }
            (HelperTask::Install { first_install }, HelperOutcome::Exited(0)) => {
                self.after_install(first_install);
            }
            (task, outcome) => {
                let what = if matches!(task, HelperTask::Uninstall) { "removed" } else { "set up" };
                let detail = outcome.failure().unwrap_or_default();
                message_box(
                    self.hwnd,
                    &format!("The background service could not be {what}.\n\n{detail}"),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    }

    fn after_install(&mut self, first_install: bool) {
        let Ok(installed) = install::install_dir().map(|d| d.join("autogamma.exe")) else { return };
        // A first install starts with Windows by default; later repairs keep the user's choice but
        // repoint it at the installed copy.
        if (first_install || autostart::is_enabled())
            && let Err(e) = autostart::enable(&installed)
        {
            tracing::warn!("enabling Start with Windows: {e}");
        }
        let current = std::env::current_exe().ok();
        let running_installed = current.as_deref().is_some_and(|c| same_file(c, &installed));
        if running_installed {
            self.balloon("autogamma is set up", "Gamma now follows what each display shows.", false);
        } else {
            tracing::info!(path = %installed.display(), "handing over to the installed copy");
            self.handover(&installed, &[]);
        }
    }

    /// Starts `exe` and exits, leaving the ramps as they are for it to adopt.
    fn handover(&mut self, exe: &Path, args: &[&str]) {
        // Release the single-instance mutex first so the new copy can start.
        drop(self.instance_mutex.take());
        let Err(error) = std::process::Command::new(exe).args(args).spawn() else {
            self.remove_shell_icon();
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(self.hwnd) };
            return;
        };
        tracing::error!("starting {}: {error}", exe.display());
        // Carry on as the running copy, which must hold the mutex again so no second tray can start.
        match claim_instance() {
            Ok(Some(mutex)) => self.instance_mutex = Some(mutex),
            Ok(None) => {
                tracing::warn!("another autogamma started meanwhile; leaving it in charge");
                self.exit();
                return;
            }
            Err(e) => tracing::error!("{e:#}"),
        }
        self.balloon(
            "autogamma could not restart",
            &format!("Starting {} failed: {error}. Quit autogamma and start it again.", exe.display()),
            true,
        );
    }

    fn on_link_status(&mut self) {
        let status = self.shared.status();
        if status == self.status {
            return;
        }
        tracing::info!(?status, "service link");
        if status == LinkStatus::NotInstalled && !self.setup_hint_shown {
            self.setup_hint_shown = true;
            self.balloon(
                "One-time setup needed",
                "autogamma needs a small background service to see which apps use HDR. Click the icon \
                 and choose \"Set up background service\" (asks for administrator approval).",
                false,
            );
        }
        self.status = status;
        self.evaluate();
    }

    // ---- shell icon -------------------------------------------------------------------------

    fn icon_spec(&self) -> IconSpec {
        let alert =
            matches!(self.status, LinkStatus::NotInstalled | LinkStatus::NotRunning | LinkStatus::Failed(_));
        let glyph = if self.config.paused {
            Glyph::Paused
        } else if self.managed.is_empty() || self.assessments.iter().all(|a| a.stable.is_none()) {
            Glyph::Idle
        } else if self
            .managed
            .iter()
            .any(|d| self.corrector.is_correcting(d) || self.corrector.is_releasing(d))
        {
            Glyph::Correcting
        } else {
            Glyph::Passthrough
        };
        IconSpec { glyph, alert }
    }

    fn status_lines(&self) -> Vec<String> {
        let headline = match &self.status {
            LinkStatus::NotInstalled => Some("Background service not set up".to_owned()),
            LinkStatus::NotRunning => Some("Background service not running".to_owned()),
            LinkStatus::Failed(e) => Some(format!("Service problem: {e}")),
            LinkStatus::Connecting => Some("Connecting to the background service…".to_owned()),
            LinkStatus::Connected { .. } => None,
        };
        let mut lines: Vec<String> = headline.into_iter().collect();
        if self.config.paused {
            lines.push("Paused: no corrections".into());
        }
        if self.managed.is_empty() {
            lines.push("No HDR displays: nothing to correct".into());
        }
        for a in &self.assessments {
            let name = self
                .displays
                .iter()
                .find(|d| d.id == a.display)
                .map_or_else(|| a.display.to_string(), |d| d.friendly_name.clone());
            let line = match &a.stable {
                None => format!("{name}: settling…"),
                Some(s) => {
                    let app = s.exe.as_deref().unwrap_or("desktop");
                    let mode =
                        if s.mode == PresentationMode::Unknown { PresentationMode::Sdr } else { s.mode };
                    // What the display actually shows, which a failed write or a pause can keep from
                    // matching the decision.
                    let correcting = self.corrector.is_correcting(&a.display);
                    let wanted = s.decision.correction == Correction::On && !self.config.paused;
                    let action = if self.corrector.is_releasing(&a.display) {
                        "switching correction off…"
                    } else if correcting == wanted {
                        if correcting { "correcting" } else { "not correcting" }
                    } else if wanted {
                        "correction failed, retrying"
                    } else {
                        "correcting"
                    };
                    let why = if s.decision.reason == Reason::AppOverride && correcting == wanted {
                        " (your choice)"
                    } else {
                        ""
                    };
                    format!("{name}: {app} · {mode} · {action}{why}")
                }
            };
            lines.push(line);
        }
        lines
    }

    fn refresh_shell_icon(&mut self) {
        let spec = self.icon_spec();
        let mut tooltip = format!("autogamma\n{}", self.status_lines().join("\n"));
        if tooltip.chars().count() > 127 {
            tooltip = tooltip.chars().take(126).chain(std::iter::once('…')).collect();
        }
        let icon_changed = self.icon.as_ref().is_none_or(|(s, _)| *s != spec);
        if icon_changed {
            match icon::create(spec, icon_size()) {
                Ok(handle) => self.icon = Some((spec, handle)),
                Err(e) => tracing::warn!("drawing the tray icon: {e}"),
            }
        }
        if !icon_changed && self.icon_added && tooltip == self.tooltip {
            return;
        }
        self.tooltip = tooltip;
        let mut data = self.notify_data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_APP_TRAY;
        data.hIcon = self.icon.as_ref().map_or_else(HICON::default, |(_, h)| **h);
        copy_wide(&mut data.szTip, &self.tooltip);
        if self.icon_added {
            // SAFETY: `data` is fully initialized.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
        } else {
            // SAFETY: as above.
            self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const data) }.as_bool();
            if self.icon_added {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                // SAFETY: as above.
                let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &raw const data) };
            }
        }
    }

    fn balloon(&self, title: &str, text: &str, warning: bool) {
        let mut data = self.notify_data();
        data.uFlags = NIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = (if warning { NIIF_WARNING } else { NIIF_INFO }) | NIIF_RESPECT_QUIET_TIME;
        // SAFETY: `data` is fully initialized.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
    }

    fn notify_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_u32::<NOTIFYICONDATAW>(),
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    fn remove_shell_icon(&mut self) {
        if self.icon_added {
            let data = self.notify_data();
            // SAFETY: `data` identifies our icon.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
            self.icon_added = false;
        }
    }

    /// The service has been gone for [`outage::GRACE`]: hand the displays back to Windows (see
    /// [`outage`]).
    fn release_for_outage(&mut self) {
        if self.managed.iter().any(|id| self.corrector.is_correcting(id)) {
            tracing::warn!(
                "service unavailable for {}s; restoring default gamma until it is back",
                outage::GRACE.as_secs()
            );
            self.release_managed();
        }
        // Once the service is back, the first synced tick applies every display again.
        self.controller.reissue_all();
    }

    /// Puts identity on every managed display, guarded or not.
    fn release_managed(&mut self) {
        for id in &self.managed {
            if let Some(screen) = self.displays.iter().find(|d| d.id == *id)
                && let Err(e) = self.corrector.release(screen)
            {
                tracing::warn!(display = screen.friendly_name, "restoring identity: {e}");
            }
        }
    }

    fn kill_timer(&self, id: usize) {
        // SAFETY: our window; killing a timer that is not set is harmless.
        let _ = unsafe { KillTimer(Some(self.hwnd), id) };
    }

    // ---- leaving ----------------------------------------------------------------------------

    /// Restores identity everywhere and removes the icon. Idempotent.
    fn shutdown(&mut self) {
        for (id, e) in self.corrector.release_all() {
            tracing::warn!(display = %id, "restoring identity: {e}");
        }
        self.hooks.clear();
        self.remove_shell_icon();
    }

    fn exit(&mut self) {
        tracing::info!("exiting");
        self.shutdown();
        // SAFETY: our window.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

/// Takes the single-instance mutex, or `None` if another tray holds it.
fn claim_instance() -> anyhow::Result<Option<Owned<HANDLE>>> {
    // SAFETY: valid name; the caller keeps the handle for as long as it is the running tray.
    let mutex = unsafe { CreateMutexW(None, true, MUTEX_NAME) }.context("creating the instance mutex")?;
    // SAFETY: reads this thread's last error, set by CreateMutexW.
    let taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: a fresh handle we own.
    let mutex = unsafe { Owned::new(mutex) };
    Ok((!taken).then_some(mutex))
}

fn icon_size() -> u32 {
    // SAFETY: no preconditions.
    let dpi = unsafe { GetDpiForSystem() };
    // SAFETY: no preconditions.
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    u32::try_from(size).ok().filter(|&s| s > 0).unwrap_or(16)
}

/// Opens a file, folder or URL the way Explorer would.
fn shell_open(target: impl AsRef<OsStr>) -> bool {
    let target = HSTRING::from(target.as_ref());
    // SAFETY: valid strings.
    let result = unsafe { ShellExecuteW(None, w!("open"), &target, None, None, SW_SHOWNORMAL) };
    // Values above 32 mean success.
    result.0.addr() > 32
}

fn message_box(
    hwnd: HWND,
    text: &str,
    style: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE,
) -> i32 {
    // SAFETY: valid strings and our window as the owner.
    unsafe { MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("autogamma"), style) }.0
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
