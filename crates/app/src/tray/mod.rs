//! The tray app: decides and applies corrections in the user's session.
//!
//! One UI thread owns everything (window, controller, gamma ramps). The service link runs on its own
//! thread and only touches the shared replica. Decisions re-run when the presentation state changes,
//! when focus moves (an out-of-context `WinEvent` hook: no injection), when a debounce deadline passes,
//! and once a second as a heartbeat.

mod icon;
mod link;
mod menu;

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Context as _;
use autogamma_core::PresentationMode;
use autogamma_core::policy::{Correction, Reason};
use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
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
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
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
const WM_APP_SETUP_DONE: u32 = WM_APP + 5;
const WM_APP_ANOTHER_INSTANCE: u32 = WM_APP + 6;

const TIMER_HEARTBEAT: usize = 1;
const TIMER_DEADLINE: usize = 2;
const TIMER_DISPLAYS: usize = 3;

const TRAY_ID: u32 = 1;
/// `NIN_SELECT | NINF_KEY`: the icon was activated from the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 0x1;

/// Exit codes of the elevated helper, as reported to `WM_APP_SETUP_DONE`.
const HELPER_DECLINED: usize = usize::MAX;
const HELPER_FAILED_TO_RUN: usize = usize::MAX - 1;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}
/// Our window, for the `WinEvent` callback (which carries no context).
static WINDOW: AtomicUsize = AtomicUsize::new(0);
static FOCUS_POSTED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicUsize = AtomicUsize::new(0);

/// Runs the tray until the user exits. Returns the process exit code.
pub fn run() -> anyhow::Result<i32> {
    // SAFETY: called before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    // SAFETY: valid name; we keep the handle for the life of the process.
    let mutex = unsafe { CreateMutexW(None, true, MUTEX_NAME) }.context("creating the instance mutex")?;
    // SAFETY: reads this thread's last error, set by CreateMutexW.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: valid class name.
        if let Ok(other) = unsafe { FindWindowW(CLASS_NAME, None) } {
            // SAFETY: the other instance's window gets a message it understands.
            let _ = unsafe { PostMessageW(Some(other), WM_APP_ANOTHER_INSTANCE, WPARAM(0), LPARAM(0)) };
        }
        return Ok(0);
    }
    // SAFETY: a fresh handle we own.
    let mutex = unsafe { Owned::new(mutex) };

    let hwnd = create_window()?;
    WINDOW.store(hwnd.0.expose_provenance(), Ordering::Relaxed);
    // SAFETY: a valid message name.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.store(taskbar_created as usize, Ordering::Relaxed);

    let app = App::new(hwnd, mutex);
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    with_app(App::start);

    let mut msg = MSG::default();
    // SAFETY: the standard message loop, on the thread that owns the window.
    while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
        // SAFETY: `msg` was filled by GetMessageW.
        let _ = unsafe { TranslateMessage(&raw const msg) };
        // SAFETY: as above.
        unsafe { DispatchMessageW(&raw const msg) };
    }
    let code = i32::try_from(msg.wParam.0).unwrap_or(0);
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

#[derive(Clone, Copy, Debug)]
struct HelperRun {
    /// A first-time install also turns on Start with Windows.
    first_install: bool,
}

struct App {
    hwnd: HWND,
    /// Held while running so a second launch finds us; released to hand over to an installed copy.
    instance_mutex: Option<Owned<HANDLE>>,
    shared: Arc<Shared>,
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
    /// The elevated setup helper, while it runs.
    helper: Option<HelperRun>,
    setup_hint_shown: bool,
    beats: u64,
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
            helper: None,
            setup_hint_shown: false,
            beats: 0,
        }
    }

    fn start(&mut self) {
        tracing::info!(version = crate::VERSION, displays = ?self.managed, "tray starting");
        let notify = Notify {
            hwnd: self.hwnd.0.expose_provenance(),
            state_changed: WM_APP_STATE,
            status_changed: WM_APP_LINK,
        };
        if let Err(e) = link::spawn(Arc::clone(&self.shared), notify) {
            tracing::error!("starting the service link: {e}");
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
                if event == WM_CONTEXTMENU || event == NIN_SELECT || event == NIN_KEYSELECT {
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
            WM_APP_SETUP_DONE => self.on_setup_done(wparam.0, lparam.0 != 0),
            WM_APP_ANOTHER_INSTANCE => {
                self.balloon("autogamma is already running", "It lives in the notification area.", false);
            }
            WM_TIMER => match wparam.0 {
                TIMER_HEARTBEAT => self.heartbeat(),
                TIMER_DEADLINE => self.evaluate(),
                TIMER_DISPLAYS => {
                    self.kill_timer(TIMER_DISPLAYS);
                    self.refresh_displays();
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
            self.assessments.clear();
            self.refresh_shell_icon();
            return;
        }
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
        FOCUS_POSTED.store(false, Ordering::Release);
        if self.beats.is_multiple_of(2) {
            self.refresh_displays();
            self.reload_config_if_changed();
        }
        if self.beats.is_multiple_of(replica::PRUNE_INTERVAL.as_secs()) {
            self.shared.replica().prune(autogamma_etw::now(), replica::live_window);
        }
        if !self.config.paused {
            let restored = self.corrector.verify_and_restore();
            if restored > 0 {
                tracing::info!(restored, "re-applied gamma ramps something else overwrote");
            }
        }
        self.evaluate();
    }

    fn schedule_display_refresh(&self) {
        // SAFETY: our window.
        unsafe { SetTimer(Some(self.hwnd), TIMER_DISPLAYS, 500, None) };
    }

    fn refresh_displays(&mut self) {
        let fresh = match active_displays() {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::warn!("enumerating displays: {e}");
                return;
            }
        };
        if fresh == self.displays {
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
            self.displays.clear(); // forces refresh_displays to recompute management
            self.refresh_displays();
        }
        if self.config.paused && !old.paused {
            self.release_managed();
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
            Command::SetupService => self.start_helper("install"),
            Command::RemoveService => {
                let text = "Remove the autogamma background service?\n\nWithout it autogamma cannot tell HDR from \
                            SDR apps, so the tray app will exit and gamma returns to normal.";
                if message_box(self.hwnd, text, MB_OKCANCEL | MB_ICONWARNING) == IDOK.0 {
                    self.start_helper("uninstall");
                }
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

    // ---- service setup ----------------------------------------------------------------------

    fn start_helper(&mut self, verb: &'static str) {
        if self.helper.is_some() {
            return;
        }
        self.helper = Some(HelperRun { first_install: self.status == LinkStatus::NotInstalled });
        let hwnd = self.hwnd.0.expose_provenance();
        let spawned = std::thread::Builder::new().name("elevated-helper".into()).spawn(move || {
            let code = match install::run_elevated(verb) {
                Ok(Some(code)) => code as usize,
                Ok(None) => HELPER_DECLINED,
                Err(e) => {
                    tracing::error!("running the elevated helper: {e:#}");
                    HELPER_FAILED_TO_RUN
                }
            };
            let lparam = LPARAM(isize::from(verb == "uninstall"));
            let window = HWND(std::ptr::with_exposed_provenance_mut(hwnd));
            // SAFETY: posting to our own window.
            let _ = unsafe { PostMessageW(Some(window), WM_APP_SETUP_DONE, WPARAM(code), lparam) };
        });
        if spawned.is_err() {
            self.helper = None;
        }
    }

    fn on_setup_done(&mut self, code: usize, uninstall: bool) {
        let first_install = self.helper.take().is_some_and(|h| h.first_install);
        match code {
            HELPER_DECLINED => {}
            0 if uninstall => {
                // Without the service there is nothing to decide with: leave cleanly.
                let _ = autostart::disable();
                self.exit();
            }
            0 => self.after_install(first_install),
            _ => {
                let detail = install::last_helper_error().unwrap_or_else(|| "see the log folder".into());
                let what = if uninstall { "removed" } else { "set up" };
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
            self.handover(&installed);
        }
    }

    /// Starts `exe` and exits, leaving the ramps as they are for it to adopt.
    fn handover(&mut self, exe: &std::path::Path) {
        // Release the single-instance mutex first so the new copy can start.
        drop(self.instance_mutex.take());
        match std::process::Command::new(exe).spawn() {
            Ok(_) => {
                self.remove_shell_icon();
                // SAFETY: our window.
                let _ = unsafe { DestroyWindow(self.hwnd) };
            }
            Err(e) => tracing::error!("starting {}: {e}", exe.display()),
        }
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
        } else if self.managed.iter().any(|d| self.controller.issued(d) == Some(Correction::On)) {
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
                    let action = match s.decision.correction {
                        Correction::On => "correcting",
                        Correction::Off => "not correcting",
                    };
                    let why = if s.decision.reason == Reason::AppOverride { " (your choice)" } else { "" };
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

fn icon_size() -> u32 {
    // SAFETY: no preconditions.
    let dpi = unsafe { GetDpiForSystem() };
    // SAFETY: no preconditions.
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    u32::try_from(size).ok().filter(|&s| s > 0).unwrap_or(16)
}

fn shell_open(path: &std::path::Path) -> bool {
    let target = HSTRING::from(path.as_os_str());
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

fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
