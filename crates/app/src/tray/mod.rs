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
//! `link` keeps the service connection. Window messages reach the app as `event`s through `dispatch`,
//! which opens the menu and dialogs `modal` lines up only between handlers: a message that comes in
//! while one is open is handled as usual. `notices` brings changes Windows sends no message for, and
//! `watch` checks the displays closely for a moment after anything a ramp reset may follow.

mod dispatch;
mod displays;
mod event;
mod icon;
mod link;
mod menu;
mod modal;
mod notices;
mod outage;
mod settle;
mod setup;
mod shell;
mod theme;
mod updates;
mod watch;

use std::ffi::OsStr;
use std::os::windows::io::AsRawHandle as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use autogamma_core::policy::Correction;
use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{HPOWERNOTIFY, RegisterPowerSettingNotification};
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, FindWindowW, GW_ENABLEDPOPUP, GetMessageW,
    GetWindow, GetWindowThreadProcessId, HICON, KillTimer, MESSAGEBOX_RESULT, MSG, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SW_SHOWNORMAL, SetForegroundWindow, SetTimer,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_POWERBROADCAST, WM_SETTINGCHANGE, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, Owned, PCWSTR, w};

use self::dispatch::{Dispatch, Handler};
use self::event::Event;
use self::icon::IconSpec;
use self::link::{LinkStatus, Shared};
use self::menu::{Activation, Command, Entry, MenuState};
use self::modal::{Dialog, FollowUp, Modal, Modals};
use self::outage::Outage;
use self::settle::{DisplayEvent, DisplayPower, Settle};
pub use self::setup::uninstall;
use self::setup::{FirstLook, HelperOutcome, HelperTask};
use self::updates::{UpdateDone, Updates};
use self::watch::Watch;
use crate::config::{self, Config, ConfigError, ConfigFile};
use crate::controller::{Assessment, Controller};
use crate::corrector::Corrector;
use crate::desktop::Win32Desktop;
use crate::install::{self, autostart};
use crate::replica;
use crate::win::{ComApartment, size_u32};

const CLASS_NAME: PCWSTR = w!("autogamma.tray");
const MUTEX_NAME: PCWSTR = w!("Local\\autogamma.tray");

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_STATE: u32 = WM_APP + 2;
const WM_APP_LINK: u32 = WM_APP + 3;
const WM_APP_FOCUS: u32 = WM_APP + 4;
/// A worker thread finished: drain [`App::done`].
const WM_APP_WORK_DONE: u32 = WM_APP + 5;
const WM_APP_ANOTHER_INSTANCE: u32 = WM_APP + 6;
/// A monitor's stored settings changed (see [`notices`]).
const WM_APP_MONITORS: u32 = WM_APP + 7;

const TIMER_HEARTBEAT: usize = 1;
const TIMER_DEADLINE: usize = 2;
const TIMER_DISPLAYS: usize = 3;
/// The next close check of the displays (see [`watch`]).
const TIMER_WATCH: usize = 4;
/// The next step of a correction fading on or off.
const TIMER_FADE: usize = 6;

const TRAY_ID: u32 = 1;

/// How many times exiting writes identity where a correction has not come off yet, and how long
/// apart: nothing retries it once the tray is gone.
const EXIT_TRIES: u32 = 5;
const EXIT_RETRY: Duration = Duration::from_millis(100);

thread_local! {
    static APP: Dispatch<App> = const { Dispatch::new() };
}
/// Our window, for the `WinEvent` callback (which carries no context), the threads that post to it,
/// and the menus and dialogs (which open with the app released).
static WINDOW: AtomicUsize = AtomicUsize::new(0);
static FOCUS: Coalesced = Coalesced::new(WM_APP_FOCUS);
/// Set when a window came to the front since the app last looked: the one kind of focus event a
/// ramp reset follows.
static FRONT_CHANGED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Runs the tray until the user exits. Returns the process exit code. `after_update`: started by the
/// previous version once it installed this one. Only logged: like Windows' own updates, a successful
/// one says nothing, and the previous version has already reported any failure.
pub fn run(after_update: bool) -> anyhow::Result<i32> {
    // For ShellExecute: the menu opens the settings, the log folder and release notes with it.
    let _com = ComApartment::sta();
    let Some(mutex) = claim_instance()? else {
        if install::replaces_installation() {
            // A newer download, run while the copy it replaces is up.
            return Ok(setup::upgrade_under_running_tray());
        }
        // SAFETY: valid class name.
        if let Ok(other) = unsafe { FindWindowW(CLASS_NAME, None) } {
            // SAFETY: the other instance's window gets a message it understands.
            let _ = unsafe { PostMessageW(Some(other), WM_APP_ANOTHER_INSTANCE, WPARAM(0), LPARAM(0)) };
        }
        return Ok(0);
    };
    let Some(mutex) = setup::stand_back_for_installed(mutex) else { return Ok(0) };

    theme::follow_app_theme();
    let hwnd = create_window()?;
    WINDOW.store(hwnd.0.expose_provenance(), Ordering::Relaxed);
    // SAFETY: a valid message name.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.store(taskbar_created, Ordering::Relaxed);

    let app = App::new(hwnd, mutex);
    APP.with(|dispatch| dispatch.install(app));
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
    drop(APP.with(Dispatch::take));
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

/// Runs `f` on the app, then handles the events that reached the window meanwhile and opens the menus
/// and dialogs it asked for, with the app released (see [`dispatch`]). `None`, without running `f`,
/// when a caller further up this thread's stack holds the app, or there is none.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|dispatch| dispatch.with(f))
}

/// The tray's window.
fn window() -> HWND {
    HWND(std::ptr::with_exposed_provenance_mut(WINDOW.load(Ordering::Relaxed)))
}

/// Posts `message` to the tray's window, from any thread. Whether it was posted.
fn post(message: u32) -> bool {
    // SAFETY: PostMessageW is thread-safe; a stale window just makes it fail.
    unsafe { PostMessageW(Some(window()), message, WPARAM(0), LPARAM(0)) }.is_ok()
}

/// A message posted to the tray's window once until the app handles it: a burst of reasons to post it
/// says no more than one does.
#[derive(Debug)]
struct Coalesced {
    message: u32,
    posted: AtomicBool,
}

impl Coalesced {
    const fn new(message: u32) -> Self {
        Self { message, posted: AtomicBool::new(false) }
    }

    /// Posts the message, unless one is waiting. One that could not be posted holds back no other.
    fn post(&self) {
        if !self.posted.swap(true, Ordering::AcqRel) && !post(self.message) {
            self.seen();
        }
    }

    /// The app has the message: the next [`Self::post`] posts another.
    fn seen(&self) {
        self.posted.store(false, Ordering::Release);
    }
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
    let taskbar_created = TASKBAR_CREATED.load(Ordering::Relaxed);
    let Some(event) = Event::from_message(msg, wparam, lparam, taskbar_created) else {
        // SAFETY: forwarding the message we received.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    // Handled now or, while a handler further up the stack runs, as soon as it returns; the answer is
    // the same either way. Should the session end while a handler waits on another process (Explorer,
    // say), the correction comes off only once that wait is over, and Windows may end the process
    // first.
    APP.with(|dispatch| dispatch.deliver(event));
    if msg == WM_POWERBROADCAST {
        // SAFETY: as above; it answers TRUE.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    } else {
        LRESULT(0)
    }
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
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
    if event == EVENT_SYSTEM_FOREGROUND {
        FRONT_CHANGED.store(true, Ordering::Release);
    }
    FOCUS.post();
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
    /// Whether `managed` must be worked out again at the next display scan that succeeds, whatever it
    /// finds. A settings change asks for it (an exclusion added or removed), and a scan that fails
    /// leaves it owed: that is no reason to keep correcting a display just excluded.
    recount: bool,
    /// Why the last display scan failed, as they all do while the session is disconnected: each
    /// failure is logged once, and its end.
    display_error: Option<String>,
    /// The displays the last refresh kept as they were known, though it could not read them: the
    /// next refresh does not keep them again while no display event is on its way (see
    /// `displays::carry_over`).
    carried: Vec<DisplayId>,
    controller: Controller<DisplayId>,
    corrector: Corrector,
    config_file: Option<ConfigFile>,
    config: Config,
    /// Why the settings file does not load, until it does. The menu and tooltip say so, and nothing
    /// replaces the file meanwhile (see [`ConfigFile::save`]).
    config_error: Option<ConfigError>,
    /// Why a change from the menu could not be written to the settings file, which loads. The change
    /// holds until one is written or the file is reloaded, and the menu and tooltip say it is not saved.
    save_error: Option<ConfigError>,
    assessments: Vec<Assessment<DisplayId>>,
    icon: Option<(IconSpec, Owned<HICON>)>,
    icon_added: bool,
    /// The tooltip the shell last took: empty if it has none of ours, or refused the last change.
    tooltip: String,
    /// When to try again after the shell refused a change to the icon.
    icon_retry: Option<Instant>,
    hooks: Vec<Owned<HWINEVENTHOOK>>,
    /// Worker threads report here, then post `WM_APP_WORK_DONE`, which drains it.
    done: (Sender<Done>, Receiver<Done>),
    /// The elevated helper's task, while it runs.
    helper: Option<HelperTask>,
    updates: Updates,
    first_look: FirstLook,
    beats: u64,
    outage: Outage,
    /// The menu and dialogs, opened by [`dispatch`] while no handler runs.
    modals: Modals,
    /// Set once the gamma ramps are put back for good (exit, the session ending) or left to the
    /// installed copy: from then on nothing is handled or opened, so no event still waiting can
    /// correct a display again.
    leaving: bool,
    /// The close checks of the displays that follow anything a ramp reset may follow.
    watch: Watch,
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
        let scanned = active_displays(&[]);
        let display_error = displays::scan_error(&scanned);
        if let Some(e) = &display_error {
            // Those not read in full are read again by the heartbeat, which logs when they are.
            if scanned.is_ok() {
                tracing::warn!("enumerating displays: {e}");
            } else {
                tracing::error!("enumerating displays: {e}");
            }
        }
        let displays = scanned.map_or_else(|_| Vec::new(), |(displays, _)| displays);
        let announced = updates::announced_file()
            .inspect_err(|e| tracing::warn!("no place to remember announced updates: {e}"))
            .ok();
        let parts = Self::from_parts(hwnd, config_file, config, displays, Updates::new(announced));
        Self { instance_mutex: Some(instance), config_error, display_error, ..parts }
    }

    /// The app on these settings, displays and updates, as [`Self::new`] reads them, before it
    /// starts. Tests make it with no window.
    fn from_parts(
        hwnd: HWND,
        config_file: Option<ConfigFile>,
        config: Config,
        displays: Vec<Display>,
        updates: Updates,
    ) -> Self {
        let managed = config.managed_ids(&displays);
        let corrector = Corrector::new(config.gamma.into());
        Self {
            hwnd,
            instance_mutex: None,
            shared: Shared::new(),
            link_thread: None,
            settle: Settle::default(),
            display_power: DisplayPower::default(),
            display_power_notify: None,
            status: LinkStatus::Connecting,
            desktop: Win32Desktop::new(),
            corrector,
            displays,
            managed,
            recount: false,
            display_error: None,
            carried: Vec::new(),
            controller: Controller::default(),
            config_file,
            config,
            config_error: None,
            save_error: None,
            assessments: Vec::new(),
            icon: None,
            icon_added: false,
            tooltip: String::new(),
            icon_retry: None,
            hooks: Vec::new(),
            done: mpsc::channel(),
            helper: None,
            updates,
            first_look: FirstLook::default(),
            beats: 0,
            outage: Outage::default(),
            modals: Modals::default(),
            leaving: false,
            watch: Watch::default(),
        }
    }

    fn start(&mut self, after_update: bool) {
        tracing::info!(version = crate::VERSION, after_update, displays = ?self.managed, "tray starting");
        match link::spawn(Arc::clone(&self.shared)) {
            Ok(thread) => self.link_thread = Some(thread),
            Err(e) => tracing::error!("starting the service link: {e}"),
        }
        if let Err(e) = notices::spawn() {
            tracing::warn!("no change notices (the heartbeat still checks): {e}");
        }
        self.install_hooks();
        if self.config.paused {
            self.release_managed(true);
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

    fn heartbeat(&mut self) {
        self.beats += 1;
        self.unstick_link();
        // The net under the notices and the close checks, which should have brought every change
        // first: what it still finds is logged with the heartbeat as its cause. It leaves alone what
        // settling display events or running close checks will read anyway.
        let now = Instant::now();
        let settling = self.settle.pending();
        if !settling && !self.watch.scans(now) {
            self.refresh_displays(false);
        }
        if self.config_file.as_mut().is_some_and(ConfigFile::settled_change) {
            self.load_config();
        }
        if self.beats.is_multiple_of(replica::PRUNE_INTERVAL.as_secs()) {
            self.shared.replica().prune(autogamma_etw::now(), replica::live_window);
        }
        // Also while paused, disconnected or settling: nothing is guarded then, but a correction
        // whose removal failed is retried until it is gone.
        if !self.watch.active(now) {
            self.restore_ramps();
        }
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

    /// Loads the settings file if it changed on disk, without waiting for it to stop changing.
    fn reload_config_if_changed(&mut self) {
        if self.config_file.as_ref().is_some_and(ConfigFile::changed_on_disk) {
            self.load_config();
        }
    }

    /// Loads the settings file and switches to what it says, or says what is wrong with it.
    fn load_config(&mut self) {
        let Some(file) = &mut self.config_file else { return };
        match file.load() {
            Ok(config) => {
                tracing::info!("settings file changed; reloading");
                self.config_error = None;
                self.save_error = None;
                self.set_config(config);
            }
            // The settings in effect stay, and the icon, tooltip and menu say what is wrong. Whoever
            // just saved the file is also told, once per mistake: not again for a save that leaves it
            // in, and not at startup, where nobody is editing.
            // A file that cannot be read is tried again at every check, so the log gets one line
            // per mistake too, not one a second for as long as it lasts.
            Err(e) => {
                if !self.config_error.as_ref().is_some_and(|known| known.same_as(&e)) {
                    tracing::error!("{e}");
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
            self.release_managed(false);
        }
        if old.check_for_updates != self.config.check_for_updates {
            self.update_checks_changed();
        }
        if redecides(&old, &self.config) {
            self.controller.reissue_all();
        }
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
                Ok(()) => (self.config_error, self.save_error) = (None, None),
                // Also a file another program held for a moment, as the save read it first: that says
                // nothing about whether it loads, and nothing would read it again unless it changed.
                Err(e) if matches!(e, ConfigError::Write { .. }) || e.unread() => {
                    tracing::error!("{e}");
                    self.balloon("Could not save settings", &e.to_string(), true);
                    self.save_error = Some(e);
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

    // ---- menu and dialogs ---------------------------------------------------------------------

    fn icon_clicked(&mut self, activation: Activation) {
        // The menu would cover a question still waiting for an answer, which may be behind other
        // windows: bring the question forward instead.
        if !self.modals.dialog_open() {
            self.modals.menu(activation, Instant::now());
            return;
        }
        // SAFETY: our window. While a dialog is open, it is the enabled pop-up our window owns.
        if let Ok(dialog) = unsafe { GetWindow(self.hwnd, GW_ENABLEDPOPUP) }
            && dialog != self.hwnd
        {
            // SAFETY: a window handle; the click on our icon lets this process take the foreground.
            let _ = unsafe { SetForegroundWindow(dialog) };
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
            autostart: autostart::is_enabled(),
            service_installed: !matches!(self.status, LinkStatus::NotInstalled),
            service_healthy: !self.link_line().1,
            helper_running: self.helper.is_some(),
            updates: self.update_view(),
        }
    }

    /// Runs `command`, chosen from a menu that has just closed, against the app as it is now: the
    /// menu showed it as it was when it opened, and things may have moved on while it was open.
    fn run_command(&mut self, command: Command) {
        match command {
            Command::SetPaused(paused) => self.update_config(|c| c.paused = paused),
            Command::SetGamma(gamma) => self.update_config(|c| c.gamma = gamma),
            Command::SetAutoHdr(correction) => self.update_config(|c| c.policy.auto_hdr = correction),
            Command::AppOverride { exe, correction } => {
                self.update_config(|c| c.policy.set_app_override(&exe, correction));
            }
            Command::SetAutostart(enable) => self.set_autostart(enable),
            Command::OpenConfig => self.open_config(),
            Command::OpenLogs => {
                if let Ok(dir) = config::user_log_dir() {
                    shell_open(&dir);
                }
            }
            Command::SetupService => self.set_up_service(),
            Command::Uninstall => {
                let text = "Uninstall autogamma?\n\nGamma returns to normal and autogamma closes. Your settings \
                            are kept.";
                self.modals.dialog(Dialog::Confirm { text: text.into(), then: FollowUp::Uninstall });
            }
            Command::InstallUpdate(version) => self.install_update(version),
            Command::CheckForUpdates => self.check_for_update(true),
            Command::SetUpdateChecks(automatic) => self.update_config(|c| c.check_for_updates = automatic),
            Command::ShowReleaseNotes => {
                shell_open(self.release_notes_url());
            }
            Command::Exit => self.exit(),
        }
    }

    /// Acts on a dialog's answer, against the app as it is now that the dialog has closed.
    fn follow_up(&mut self, follow_up: FollowUp) {
        match follow_up {
            FollowUp::Uninstall => {
                self.start_helper(HelperTask::Uninstall);
            }
            FollowUp::SetupService => self.set_up_service(),
            FollowUp::InstallUpdate(version) => self.install_update(version),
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
            // Quoted, for a user name with a space in it. Windows paths cannot contain quotes.
            let arg = HSTRING::from(format!("\"{}\"", path.display()));
            // SAFETY: valid strings.
            unsafe { ShellExecuteW(None, w!("open"), &notepad, &arg, None, SW_SHOWNORMAL) };
        }
    }

    // ---- background work --------------------------------------------------------------------

    /// Runs `work` on a worker thread; its result arrives through [`Self::drain_work`]. False if the
    /// thread could not start.
    fn spawn_work(&self, name: &str, work: impl FnOnce() -> Done + Send + 'static) -> bool {
        let sender = self.done.0.clone();
        let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
            let _ = sender.send(work());
            post(WM_APP_WORK_DONE);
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
        let first = self.first_look.service(&status);
        self.status = status;
        match first {
            Some(setup::Service::Missing) => self.on_service_missing(),
            Some(setup::Service::Found) => self.on_service_found(),
            None => {}
        }
        self.evaluate();
    }

    fn kill_timer(&self, id: usize) {
        // SAFETY: our window; killing a timer that is not set is harmless.
        let _ = unsafe { KillTimer(Some(self.hwnd), id) };
    }

    // ---- leaving ----------------------------------------------------------------------------

    /// Restores identity everywhere, trying up to `tries` times, and removes the icon, for good.
    /// Idempotent.
    ///
    /// Identity goes wherever a correction of ours may show: where this run wrote one, and where an
    /// earlier run left one on a managed display. The displays are read again first: a GDI name may
    /// have passed to another display since the last scan.
    fn shutdown(&mut self, tries: u32) {
        self.leaving = true;
        self.follow_displays();
        let managed: Vec<Display> =
            self.displays.iter().filter(|d| self.managed.contains(&d.id)).cloned().collect();
        for (id, e) in self.corrector.release_for_good(&managed, tries, EXIT_RETRY) {
            tracing::warn!(display = %id, "restoring identity: {e}");
        }
        self.hooks.clear();
        self.remove_shell_icon();
    }

    fn exit(&mut self) {
        tracing::info!("exiting");
        self.shutdown(EXIT_TRIES);
        // SAFETY: our window. A dialog it owns goes with it.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

/// Whether going from settings `old` to `new` changes what the decisions made write, so each is
/// made again: a new curve, or resuming. What the policy decides is decided again at every
/// evaluation anyway, a change of excluded displays makes them again once the displays are read
/// (see [`App::refresh_displays`]), and the other settings write nothing.
fn redecides(old: &Config, new: &Config) -> bool {
    old.gamma != new.gamma || old.paused != new.paused
}

/// A menu or dialog, ready to open.
enum Show {
    Menu(Vec<Entry>, Activation),
    Dialog(Dialog),
}

impl Handler for App {
    type Event = Event;
    type Modal = Show;

    fn handle(&mut self, event: Event) {
        if self.leaving {
            return;
        }
        // Every line logged while acting on the event names it, the display guard's included: so
        // the logs say what found each change, and above all whether the heartbeat was first to find
        // something a notice should have brought.
        let _acting = tracing::info_span!("event", cause = %event.cause()).entered();
        match event {
            Event::IconClicked(activation) => self.icon_clicked(activation),
            // Not a reason to watch closely, though a game that rebuilds its swapchain without
            // leaving the front gets its ramp reset too: on a busy desktop some app or other changes
            // how it presents many times a minute, and the close checks would hardly ever stop. The
            // heartbeat puts that ramp back, and its log line says how often it comes to that.
            Event::StateChanged => {
                self.shared.state_message.seen();
                self.evaluate();
            }
            // A game coming to the front or leaving it is when Windows resets its display's ramp.
            // A window that only moved, was minimized or was cloaked is no such moment, and there
            // are many of those.
            Event::FocusChanged => {
                FOCUS.seen();
                let front = FRONT_CHANGED.swap(false, Ordering::AcqRel);
                self.evaluate();
                if front {
                    self.watch_closely();
                }
            }
            // The new white level can be read only a moment from now, and Windows resets the ramp a
            // moment after that: the close checks find both.
            Event::MonitorsChanged => {
                notices::MONITORS.seen();
                self.monitor_settings_changed();
            }
            Event::CloseCheck => self.close_check(),
            Event::FadeStep => self.fade_step(),
            Event::LinkChanged => self.on_link_status(),
            Event::WorkDone => self.drain_work(),
            Event::AnotherInstance => {
                self.balloon("autogamma is already running", "It lives in the notification area.", false);
            }
            Event::Heartbeat => self.heartbeat(),
            // Win32 timers repeat; `evaluate` re-arms this one when another deadline is due.
            Event::Deadline => {
                self.kill_timer(TIMER_DEADLINE);
                self.evaluate();
            }
            Event::DisplaysSettled => {
                self.kill_timer(TIMER_DISPLAYS);
                self.settle_displays();
                self.watch_closely();
            }
            // Topology, resolution, HDR toggles and SDR white level changes: let them settle first.
            Event::DisplaysChanged => {
                self.release_displays_leaving_hdr();
                self.display_event(DisplayEvent::Changed);
            }
            Event::Resumed => {
                tracing::info!("resumed from sleep");
                self.updates.resumed(Instant::now());
                self.display_event(DisplayEvent::Resumed);
            }
            Event::DisplayPower(state) => {
                if self.display_power.update(state) {
                    tracing::info!("display powered on");
                    self.display_event(DisplayEvent::DisplayOn);
                }
            }
            Event::Unlocked => self.display_event(DisplayEvent::Unlocked),
            // `taskkill` without /F, or anything else asking us to close: leave cleanly.
            Event::Close => self.exit(),
            // Windows waits for no one here.
            Event::EndSession => {
                tracing::info!("the session is ending");
                self.shutdown(1);
            }
            Event::TaskbarCreated => {
                // Explorer restarted (or the DPI changed): the icon is gone and may need a new size.
                self.icon_added = false;
                self.icon = None;
                self.icon_retry = None;
                self.refresh_shell_icon();
            }
            Event::MenuClosed(command) => {
                self.modals.closed(command.is_none().then(Instant::now));
                if let Some(command) = command {
                    self.run_command(command);
                }
            }
            Event::DialogClosed(follow_up) => {
                self.modals.closed(None);
                if let Some(follow_up) = follow_up {
                    self.follow_up(follow_up);
                }
            }
        }
    }

    fn next_modal(&mut self) -> Option<Show> {
        if self.leaving {
            return None;
        }
        Some(match self.modals.next()? {
            // Showing the app as it is now, when the menu opens.
            Modal::Menu(activation) => Show::Menu(menu::build(&self.menu_state()), activation),
            Modal::Dialog(dialog) => Show::Dialog(dialog),
        })
    }

    fn open(show: Show) -> Event {
        match show {
            Show::Menu(entries, activation) => Event::MenuClosed(menu::show(window(), &entries, activation)),
            Show::Dialog(dialog) => {
                let answer = message_box(Some(window()), &dialog);
                Event::DialogClosed(dialog.follow_up(answer))
            }
        }
    }
}

/// Asks the tray running in this session, if any, to exit as its menu's Exit does (gamma back to
/// normal), and waits a few seconds for it to go. False if it is still there: it did not go in that
/// time, or it could not be asked (a tray run as administrator takes no message from a copy that is
/// not).
fn close_running() -> bool {
    // SAFETY: valid class name.
    let Ok(window) = (unsafe { FindWindowW(CLASS_NAME, None) }) else { return true };
    let mut id = 0;
    // SAFETY: a window handle and a valid out pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&raw mut id)) };
    // SAFETY: no preconditions.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, id) }.ok();
    // SAFETY: a fresh handle we own.
    let process = process.map(|handle| unsafe { Owned::new(handle) });
    // SAFETY: the tray's window, which takes WM_CLOSE as Exit.
    if let Err(e) = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) } {
        tracing::warn!("closing the tray: {e}");
        return false;
    }
    // SAFETY: a process handle with SYNCHRONIZE access.
    process.is_none_or(|process| unsafe { WaitForSingleObject(*process, 5_000) } == WAIT_OBJECT_0)
}

/// Takes the single-instance mutex, or `None` if another tray holds it.
fn claim_instance() -> anyhow::Result<Option<Owned<HANDLE>>> {
    claim(MUTEX_NAME)
}

/// Creates the mutex `name`, or `None` if something in this session already holds one of that name.
/// Held until the handle is dropped.
fn claim(name: PCWSTR) -> anyhow::Result<Option<Owned<HANDLE>>> {
    // SAFETY: valid name; the caller keeps the handle for as long as the claim is its own.
    let mutex = unsafe { CreateMutexW(None, true, name) }.context("creating a named mutex")?;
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

/// Shows `dialog` and waits, in its own message loop, for the answer. Only with the app released (see
/// [`dispatch`]).
fn message_box(owner: Option<HWND>, dialog: &Dialog) -> MESSAGEBOX_RESULT {
    // SAFETY: valid strings, and our window or none as the owner.
    unsafe { MessageBoxW(owner, &HSTRING::from(dialog.text()), w!("autogamma"), dialog.style()) }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::config::Gamma;
    use crate::scratch::{Scratch, hold};

    /// The tray as its handlers see it, with its settings in `config_file` if any, and no window,
    /// displays, timers or service: nothing it does reaches the notification area or a display.
    pub(super) fn app(config_file: Option<ConfigFile>) -> App {
        App::from_parts(HWND::default(), config_file, Config::default(), Vec::new(), Updates::new(None))
    }

    fn says_unsaved(app: &App) -> bool {
        app.status_lines().iter().any(|line| line.contains("not saved"))
    }

    #[test]
    fn a_message_that_could_not_be_posted_does_not_hold_back_the_next() {
        // Windows posts no message that carries a pointer when sent, to whatever window.
        let coalesced = Coalesced::new(windows::Win32::UI::WindowsAndMessaging::WM_SETTEXT);
        coalesced.post();
        assert!(!coalesced.posted.load(Ordering::Acquire), "the next one posts again");
    }

    #[test]
    fn a_choice_that_could_not_be_saved_says_so_until_it_is() {
        let dir = Scratch::new("tray-unsaved");
        let path = dir.0.join("config.toml");
        // A save goes through a temporary file beside the settings, and a folder is in its place.
        let blocker = path.with_added_extension("tmp");
        fs::create_dir(&blocker).unwrap();
        let mut app = app(Some(ConfigFile::at(path.clone())));
        app.update_config(|c| c.paused = true);
        assert!(app.config.paused, "in effect until the tray exits");
        // Long after the notification has gone, the menu and the tooltip still say so. "Paused"
        // alone: a correction whose removal failed would still be on its display.
        let lines = app.status_lines();
        assert!(says_unsaved(&app) && lines.contains(&"Paused".to_owned()), "{lines:?}");
        // A file that loads, which is all that automatic update checks ask of it.
        assert!(app.config_error.is_none());

        // The next choice saves both.
        fs::remove_dir(&blocker).unwrap();
        app.update_config(|c| c.gamma = Gamma::G24);
        assert!(!says_unsaved(&app), "{:?}", app.status_lines());
        let saved = ConfigFile::at(path).load().unwrap();
        assert_eq!(saved, Config { paused: true, gamma: Gamma::G24, ..Config::default() });
    }

    #[test]
    fn an_unsaved_choice_gives_way_to_the_file_when_it_is_edited() {
        let dir = Scratch::new("tray-unsaved-reload");
        let path = dir.0.join("config.toml");
        let blocker = path.with_added_extension("tmp");
        fs::create_dir(&blocker).unwrap();
        let mut app = app(Some(ConfigFile::at(path.clone())));
        app.update_config(|c| c.paused = true);
        assert!(says_unsaved(&app));

        // Saved by an editor (which writes in place), and picked up as the heartbeat would.
        fs::write(&path, "gamma = \"2.4\"\n").unwrap();
        app.reload_config_if_changed();
        assert!(!says_unsaved(&app), "{:?}", app.status_lines());
        assert_eq!(app.config, Config { gamma: Gamma::G24, ..Config::default() });
    }

    #[test]
    fn a_choice_saved_while_another_program_holds_the_file_is_only_not_saved() {
        let dir = Scratch::new("tray-save-held");
        let path = dir.0.join("config.toml");
        fs::write(&path, "gamma = \"2.4\"\n").unwrap();
        let mut app = app(Some(ConfigFile::at(path.clone())));
        app.reload_config_if_changed();
        // An antivirus scan or a backup, over when the heartbeat next looks.
        let held = hold(&path);
        app.update_config(|c| c.paused = true);
        drop(held);
        app.reload_config_if_changed();
        // The file loads, and nothing would read it again to say so.
        assert!(app.config_error.is_none(), "{:?}", app.config_error);
        assert!(says_unsaved(&app), "{:?}", app.status_lines());

        app.update_config(|c| c.gamma = Gamma::G22);
        assert!(!says_unsaved(&app), "{:?}", app.status_lines());
        assert_eq!(ConfigFile::at(path).load().unwrap(), Config { paused: true, ..Config::default() });
    }

    #[test]
    fn only_settings_that_change_what_is_written_decide_everything_again() {
        let old = Config::default();
        assert!(!redecides(&old, &old.clone()), "a reload that changes nothing");
        assert!(!redecides(&old, &Config { check_for_updates: false, ..old.clone() }));
        let mut policy = old.clone();
        policy.policy.set_app_override("game.exe", Some(Correction::Off));
        assert!(!redecides(&old, &policy), "decided again at every evaluation");
        assert!(redecides(&old, &Config { gamma: Gamma::G24, ..old.clone() }));
        assert!(redecides(&old, &Config { paused: true, ..old.clone() }));
        assert!(redecides(&Config { paused: true, ..old.clone() }, &old));
    }
}
