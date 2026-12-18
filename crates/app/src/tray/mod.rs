//! The tray app: decides and applies corrections in the user's session.
//!
//! One UI thread owns everything (window, controller, gamma ramps). The service link runs on its own
//! thread and only touches the shared replica. Decisions re-run when the presentation state changes,
//! when focus moves (an out-of-context `WinEvent` hook: no injection), when a debounce deadline passes,
//! and once a second as a heartbeat. Slow work (the elevated helper, update checks and downloads) runs
//! on worker threads that report back through a channel.
//!
//! By concern: `displays` decides and applies, `shell` draws the notification-area icon, `theme` keeps
//! its menu in the Windows app theme, `setup` runs the elevated helper, `updates` the self-updater, and
//! `link` keeps the service connection.

mod displays;
mod icon;
mod link;
mod menu;
mod outage;
mod settle;
mod setup;
mod shell;
mod state;
mod theme;
mod updates;

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::io::AsRawHandle as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::Context as _;
use autogamma_core::policy::Correction;
use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification};
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::Shell::{NIN_BALLOONUSERCLICK, NIN_SELECT, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, FindWindowW, GetMessageW, HICON, IDOK, KillTimer,
    MB_ICONWARNING, MB_OKCANCEL, MSG, MessageBoxW, PBT_APMRESUMEAUTOMATIC, PBT_POWERSETTINGCHANGE,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SW_SHOWNORMAL, SetTimer,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPED, WTS_CONSOLE_CONNECT,
    WTS_REMOTE_CONNECT, WTS_SESSION_UNLOCK,
};
use windows::core::{HSTRING, Owned, PCWSTR, w};

use self::icon::IconSpec;
use self::link::{LinkStatus, Notify, Shared};
use self::menu::{Command, MenuState};
use self::outage::Outage;
use self::settle::{DisplayEvent, DisplayPower, Settle};
use self::setup::{HelperOutcome, HelperTask};
use self::state::StateFile;
use self::updates::{UpdateDone, Updates};
use crate::config::{self, Config, ConfigError, ConfigFile};
use crate::controller::{Assessment, Controller, ControllerConfig};
use crate::corrector::Corrector;
use crate::desktop::Win32Desktop;
use crate::install::autostart;
use crate::replica;
use crate::win::size_u32;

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
/// previous version once it installed this one. Only logged: like Windows' own updates, a successful
/// one says nothing, and the previous version has already reported any failure.
pub fn run(after_update: bool) -> anyhow::Result<i32> {
    let Some(mutex) = claim_instance()? else {
        // SAFETY: valid class name.
        if let Ok(other) = unsafe { FindWindowW(CLASS_NAME, None) } {
            // SAFETY: the other instance's window gets a message it understands.
            let _ = unsafe { PostMessageW(Some(other), WM_APP_ANOTHER_INSTANCE, WPARAM(0), LPARAM(0)) };
        }
        return Ok(0);
    };

    theme::follow_app_theme();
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
    if msg == WM_SETTINGCHANGE {
        theme::on_setting_change(lparam);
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

/// The new state of the session's display, if `lparam` of a `PBT_POWERSETTINGCHANGE` reports
/// `GUID_SESSION_DISPLAY_STATUS`.
fn session_display_state(lparam: LPARAM) -> Option<u32> {
    let setting = std::ptr::with_exposed_provenance::<POWERBROADCAST_SETTING>(lparam.0.cast_unsigned());
    if setting.is_null() {
        return None;
    }
    // SAFETY: for PBT_POWERSETTINGCHANGE, lParam points to a POWERBROADCAST_SETTING that stays
    // valid while the message is handled.
    let header = unsafe { setting.read_unaligned() };
    if header.PowerSetting != GUID_SESSION_DISPLAY_STATUS || header.DataLength != size_u32::<u32>() {
        return None;
    }
    let data = setting.wrapping_byte_add(std::mem::offset_of!(POWERBROADCAST_SETTING, Data)).cast::<u32>();
    // SAFETY: `Data` holds `DataLength` (4) bytes: the DWORD state.
    Some(unsafe { data.read_unaligned() })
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
    /// Display events waiting for the displays to settle.
    settle: Settle,
    /// Whether the session's display is powered, to notice it coming back on.
    display_power: DisplayPower,
    /// The `GUID_SESSION_DISPLAY_STATUS` registration, undone on drop.
    display_power_notify: Option<Owned<HPOWERNOTIFY>>,
    status: LinkStatus,
    desktop: Win32Desktop,
    displays: Vec<Display>,
    managed: Vec<DisplayId>,
    controller: Controller<DisplayId>,
    /// The replica's snapshot count the controller last ticked on. Compared rather than watching the
    /// link go down, since a modal loop can hide a whole reconnect from the UI thread.
    snapshots: u64,
    corrector: Corrector,
    config_file: Option<ConfigFile>,
    config: Config,
    /// Why the settings file does not load, until it does. The menu and tooltip say so, and nothing
    /// replaces the file meanwhile (see [`ConfigFile::save`]).
    config_error: Option<ConfigError>,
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
        let mut config_error = None;
        let (config_file, config) = match ConfigFile::user() {
            Ok(mut file) => {
                let config = file.load().unwrap_or_else(|e| {
                    tracing::error!("{e}; using defaults until it is fixed");
                    config_error = Some(e);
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
            settle: Settle::default(),
            display_power: DisplayPower::default(),
            display_power_notify: None,
            status: LinkStatus::Connecting,
            desktop: Win32Desktop::new(),
            corrector: Corrector::new(config.gamma.into()),
            displays,
            managed,
            controller: Controller::new(ControllerConfig::default()),
            snapshots: 0,
            config_file,
            config,
            config_error,
            assessments: Vec::new(),
            icon: None,
            icon_added: false,
            tooltip: String::new(),
            hooks: Vec::new(),
            done: mpsc::channel(),
            helper: None,
            updates: Updates::new(
                StateFile::user()
                    .inspect_err(|e| tracing::warn!("no place to remember announced updates: {e}"))
                    .ok(),
            ),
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
            self.release_leftovers();
        }
        // SAFETY: our window; session notifications are unregistered automatically when it is destroyed.
        if let Err(e) = unsafe { WTSRegisterSessionNotification(self.hwnd, NOTIFY_FOR_THIS_SESSION) } {
            tracing::warn!("session notifications unavailable: {e}");
        }
        // A monitor powering back on without a system resume sends nothing else. The session's
        // display (not the console's) is the one this tray's ramps are on.
        // SAFETY: our window, and a GUID that outlives the call.
        let registered = unsafe {
            RegisterPowerSettingNotification(
                HANDLE(self.hwnd.0),
                &GUID_SESSION_DISPLAY_STATUS,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };
        match registered {
            // SAFETY: a fresh registration we own (unregistered on drop).
            Ok(handle) => self.display_power_notify = Some(unsafe { Owned::new(handle) }),
            Err(e) => tracing::warn!("display power notifications unavailable: {e}"),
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
                    self.settle_displays();
                }
                _ => return None,
            },
            // Topology, resolution, HDR toggles and SDR white level changes: let them settle first.
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                self.release_displays_leaving_hdr();
                self.display_event(DisplayEvent::Changed);
            }
            WM_POWERBROADCAST => {
                match u32::try_from(wparam.0).unwrap_or(0) {
                    PBT_APMRESUMEAUTOMATIC => {
                        tracing::info!("resumed from sleep");
                        self.display_event(DisplayEvent::Resumed);
                    }
                    PBT_POWERSETTINGCHANGE => {
                        if let Some(state) = session_display_state(lparam)
                            && self.display_power.update(state)
                        {
                            tracing::info!("display powered on");
                            self.display_event(DisplayEvent::DisplayOn);
                        }
                    }
                    _ => {}
                }
                return None;
            }
            WM_WTSSESSION_CHANGE => {
                let event = u32::try_from(wparam.0).unwrap_or(0);
                if [WTS_SESSION_UNLOCK, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT].contains(&event) {
                    self.display_event(DisplayEvent::Unlocked);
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

    fn heartbeat(&mut self) {
        self.beats += 1;
        // Catch up on link-status messages a modal loop may have swallowed.
        self.on_link_status();
        // A state message dropped during a modal loop must not wedge the coalescing flag.
        self.shared.state_seen();
        self.unstick_link();
        FOCUS_POSTED.store(false, Ordering::Release);
        // While display events settle the displays are left alone: the settled refresh is moments
        // away. Otherwise they are re-read every beat, since Windows sends no message to rely on when
        // the SDR content brightness slider moves, and the correction depends on that level.
        let settling = self.settle.pending();
        if !settling {
            self.refresh_displays(false);
        }
        if self.beats.is_multiple_of(2) {
            self.reload_config_if_changed();
        }
        if self.beats.is_multiple_of(replica::PRUNE_INTERVAL.as_secs()) {
            self.shared.replica().prune(autogamma_etw::now(), replica::live_window);
        }
        // Also while paused or disconnected: nothing is guarded then, but a correction whose removal
        // failed is retried until it is gone.
        if !settling {
            let restored = self.corrector.verify_and_restore();
            if restored > 0 {
                tracing::info!(restored, "re-applied gamma ramps something else overwrote");
            }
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

    // ---- settings ---------------------------------------------------------------------------

    fn reload_config_if_changed(&mut self) {
        let Some(file) = &mut self.config_file else { return };
        if !file.changed_on_disk() {
            return;
        }
        match file.load() {
            Ok(config) => {
                tracing::info!("settings file changed; reloading");
                self.config_error = None;
                self.set_config(config);
            }
            // The settings in effect stay, and the icon, tooltip and menu say what is wrong. Whoever
            // just saved the file is also told, once per mistake: not again for a save that leaves it
            // in, and not at startup, where nobody is editing.
            Err(e) => {
                tracing::error!("{e}");
                if !self.config_error.as_ref().is_some_and(|known| known.same_as(&e)) {
                    let text = format!("{}: {}", e.summary(), e.reason());
                    self.balloon("autogamma settings not applied", &text, true);
                }
                self.config_error = Some(e);
                self.refresh_shell_icon();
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
        // Start from what the file says now, not from before an edit the heartbeat has yet to pick up:
        // saving would lose that edit, and a fix to a file that did not load would make way for the
        // defaults used meanwhile.
        self.reload_config_if_changed();
        let mut config = self.config.clone();
        change(&mut config);
        if let Some(file) = &mut self.config_file {
            match file.save(&config) {
                Ok(()) => self.config_error = None,
                Err(e @ ConfigError::Write { .. }) => {
                    tracing::error!("{e}");
                    self.balloon("Could not save settings", &e.to_string(), true);
                }
                // The file does not load, so it stays as the user wrote it: the change lasts until the
                // fixed file is reloaded or the tray exits, and the menu says it is not saved.
                Err(e) => {
                    tracing::warn!("{e}; not saving the change");
                    self.config_error = Some(e);
                }
            }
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
