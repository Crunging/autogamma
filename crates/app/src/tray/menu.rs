//! The tray menu: a plain model built from app state, rendered to a Win32 popup on demand.

use autogamma_core::policy::Correction;
use autogamma_release::Version;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, GetCursorPos, GetSystemMetrics, HMENU, MENU_ITEM_FLAGS, MENUITEMINFOW,
    MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MFT_RADIOCHECK, MIIM_FTYPE, PostMessageW,
    SM_MENUDROPALIGNMENT, SetForegroundWindow, SetMenuItemInfoW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
};
use windows::core::{HSTRING, Owned};

use super::TRAY_ID;
use crate::config::Gamma;
use crate::win::size_u32;

/// How the icon was activated, which says where its menu opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activation {
    /// The icon or its notification was clicked: at the mouse pointer.
    Pointer,
    /// The icon was chosen from the keyboard (Win+B, the arrow keys, then Enter or Space): at the
    /// icon, whose top-left corner the shell gave. The pointer may be anywhere, on another display
    /// even.
    Keyboard(POINT),
    /// The icon's shortcut menu was asked for, with a right click or from the keyboard (Shift+F10 or
    /// the menu key), which the shell does not tell apart: at the pointer if it is on the icon, else
    /// at the icon.
    ContextMenu,
}

/// What a menu item does. Settings carry the value the item showed it would set, not a toggle: the
/// command runs once the menu has closed, and the setting may have changed while it was open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Command {
    SetPaused(bool),
    SetGamma(Gamma),
    SetAutoHdr(Correction),
    /// `None` returns the app to automatic.
    AppOverride {
        exe: String,
        correction: Option<Correction>,
    },
    SetAutostart(bool),
    OpenConfig,
    OpenLogs,
    SetupService,
    Uninstall,
    /// The release the item offered.
    InstallUpdate(Version),
    CheckForUpdates,
    SetUpdateChecks(bool),
    ShowReleaseNotes,
    Exit,
}

/// A menu entry. Its text is shown as written, `&` included: no entry has a keyboard shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// Grayed informational text.
    Label(String),
    Separator,
    Item {
        text: String,
        command: Command,
        checked: bool,
        radio: bool,
    },
    Submenu {
        text: String,
        entries: Vec<Entry>,
    },
}

impl Entry {
    fn item(text: impl Into<String>, command: Command) -> Self {
        Self::Item { text: text.into(), command, checked: false, radio: false }
    }

    fn check(text: impl Into<String>, command: Command, checked: bool) -> Self {
        Self::Item { text: text.into(), command, checked, radio: false }
    }

    fn radio(text: impl Into<String>, command: Command, checked: bool) -> Self {
        Self::Item { text: text.into(), command, checked, radio: true }
    }
}

/// What the menu reflects.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // a flat view model of independent toggles
pub(super) struct MenuState {
    /// One line per managed display (`Monitor 1: game.exe · HDR10 · not correcting`), or a status line.
    pub(super) status_lines: Vec<String>,
    /// Executables currently owning a managed display, with their override.
    pub(super) apps: Vec<(String, Option<Correction>)>,
    pub(super) paused: bool,
    pub(super) gamma: Gamma,
    pub(super) auto_hdr: Correction,
    pub(super) autostart: bool,
    pub(super) service_installed: bool,
    pub(super) service_healthy: bool,
    /// The elevated helper is at work on the installation: what would start it again is grayed.
    pub(super) helper_running: bool,
    /// `None` hides updates (nothing is installed to update yet).
    pub(super) updates: Option<UpdateView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UpdateView {
    pub(super) current: String,
    /// A newer release, ready to install.
    pub(super) available: Option<Version>,
    /// Checking, downloading or installing, as a status line.
    pub(super) activity: Option<String>,
    pub(super) automatic: bool,
}

#[must_use]
pub(super) fn build(state: &MenuState) -> Vec<Entry> {
    // An item that would start the elevated helper, grayed while it runs: one runs at a time.
    let helper = |text: String, command| {
        if state.helper_running { Entry::Label(text) } else { Entry::item(text, command) }
    };
    let mut entries: Vec<Entry> = state.status_lines.iter().cloned().map(Entry::Label).collect();
    if let Some(updates) = &state.updates {
        if let Some(activity) = &updates.activity {
            entries.push(Entry::Label(activity.clone()));
        } else if let Some(version) = updates.available {
            entries.push(helper(format!("Update to autogamma {version}…"), Command::InstallUpdate(version)));
        }
    }
    entries.push(Entry::Separator);

    for (exe, current) in &state.apps {
        let choice = |text: &str, correction: Option<Correction>| {
            Entry::radio(text, Command::AppOverride { exe: exe.clone(), correction }, *current == correction)
        };
        entries.push(Entry::Submenu {
            text: exe.clone(),
            entries: vec![
                choice("Automatic", None),
                choice("Always correct", Some(Correction::On)),
                choice("Never correct", Some(Correction::Off)),
            ],
        });
    }
    entries.push(Entry::check(
        "Correct Auto HDR games",
        Command::SetAutoHdr(state.auto_hdr.toggled()),
        state.auto_hdr == Correction::On,
    ));
    entries.push(Entry::Submenu {
        text: "Target gamma".into(),
        entries: vec![
            Entry::radio("2.2 (most SDR content)", Command::SetGamma(Gamma::G22), state.gamma == Gamma::G22),
            Entry::radio("2.4 (dark-room video)", Command::SetGamma(Gamma::G24), state.gamma == Gamma::G24),
        ],
    });
    entries
        .push(Entry::item(if state.paused { "Resume" } else { "Pause" }, Command::SetPaused(!state.paused)));
    entries.push(Entry::Separator);

    entries.push(Entry::check(
        "Start with Windows",
        Command::SetAutostart(!state.autostart),
        state.autostart,
    ));
    if let Some(updates) = &state.updates {
        let mut submenu = vec![Entry::Label(format!("autogamma {}", updates.current))];
        if updates.activity.is_none() {
            submenu.push(Entry::item("Check now", Command::CheckForUpdates));
        }
        if let Some(version) = &updates.available {
            submenu.push(Entry::item(format!("What's new in {version}"), Command::ShowReleaseNotes));
        }
        submenu.push(Entry::Separator);
        submenu.push(Entry::check(
            "Check automatically",
            Command::SetUpdateChecks(!updates.automatic),
            updates.automatic,
        ));
        entries.push(Entry::Submenu { text: "Updates".into(), entries: submenu });
    }
    entries.push(Entry::item("Open settings file", Command::OpenConfig));
    entries.push(Entry::item("Open log folder", Command::OpenLogs));
    if state.service_installed {
        if !state.service_healthy {
            entries.push(helper("Repair background service…".into(), Command::SetupService));
        }
        entries.push(helper("Uninstall autogamma…".into(), Command::Uninstall));
    } else {
        entries.push(helper("Set up background service…".into(), Command::SetupService));
    }
    entries.push(Entry::Separator);
    entries.push(Entry::item("Exit", Command::Exit));
    entries
}

/// Shows `entries` where `activation` says (see [`menu_point`]) and returns the chosen command. Blocks
/// in a modal menu loop, so only with the app released (see [`super::dispatch`]).
pub(super) fn show(hwnd: HWND, entries: &[Entry], activation: Activation) -> Option<Command> {
    let mut commands = Vec::new();
    let menu = match render(entries, &mut commands) {
        Ok(menu) => menu,
        Err(e) => {
            tracing::error!("building the tray menu: {e}");
            return None;
        }
    };
    let mut pointer = POINT::default();
    // SAFETY: valid out pointer.
    let _ = unsafe { GetCursorPos(&raw mut pointer) };
    let icon = if activation == Activation::ContextMenu { icon_rect(hwnd) } else { None };
    let at = menu_point(activation, pointer, icon);
    // SAFETY: no preconditions.
    let align =
        if unsafe { GetSystemMetrics(SM_MENUDROPALIGNMENT) } != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
    // The menu only dismisses on outside clicks if our window is foreground (documented quirk), and
    // the WM_NULL afterwards makes a second click on the icon work.
    // SAFETY: `hwnd` is our live window.
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let flags = align | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD;
    // SAFETY: `menu` is a valid popup menu and `hwnd` our window.
    let chosen = unsafe { TrackPopupMenuEx(*menu, flags.0, at.x, at.y, hwnd, None) }.0;
    // SAFETY: posting to our own window.
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
    usize::try_from(chosen).ok().and_then(|id| id.checked_sub(1)).and_then(|i| commands.get(i).cloned())
}

/// Where the menu opens (the point its bottom corner goes to) for an icon activated as `activation`,
/// with the mouse pointer at `pointer` and the icon at `icon`, if the shell said where that is.
fn menu_point(activation: Activation, pointer: POINT, icon: Option<RECT>) -> POINT {
    let on = |r: &RECT| (r.left..r.right).contains(&pointer.x) && (r.top..r.bottom).contains(&pointer.y);
    match activation {
        Activation::Pointer => pointer,
        Activation::Keyboard(corner) => corner,
        Activation::ContextMenu => match icon {
            Some(icon) if !on(&icon) => POINT { x: icon.left, y: icon.top },
            _ => pointer,
        },
    }
}

/// Where the icon is on screen, if the shell says.
fn icon_rect(hwnd: HWND) -> Option<RECT> {
    let icon = NOTIFYICONIDENTIFIER {
        cbSize: size_u32::<NOTIFYICONIDENTIFIER>(),
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    };
    // SAFETY: `icon` is fully initialized and names our icon.
    unsafe { Shell_NotifyIconGetRect(&raw const icon) }
        .inspect_err(|e| tracing::debug!("finding the tray icon: {e}"))
        .ok()
}

fn render(entries: &[Entry], commands: &mut Vec<Command>) -> windows::core::Result<Owned<HMENU>> {
    // SAFETY: no preconditions.
    let menu = unsafe { CreatePopupMenu() }?;
    // SAFETY: a fresh menu we own; destroying it also destroys attached submenus.
    let menu = unsafe { Owned::new(menu) };
    for entry in entries {
        match entry {
            Entry::Label(text) => append(*menu, MF_STRING | MF_GRAYED, 0, Some(text))?,
            Entry::Separator => append(*menu, MF_SEPARATOR, 0, None)?,
            Entry::Item { text, command, checked, radio } => {
                commands.push(command.clone());
                let id = commands.len(); // 1-based; 0 means "cancelled"
                let flags = if *checked { MF_STRING | MF_CHECKED } else { MF_STRING };
                append(*menu, flags, id, Some(text))?;
                if *radio {
                    let info = MENUITEMINFOW {
                        cbSize: size_u32::<MENUITEMINFOW>(),
                        fMask: MIIM_FTYPE,
                        fType: MFT_RADIOCHECK,
                        ..Default::default()
                    };
                    // SAFETY: `info` is initialized for MIIM_FTYPE; the item was just appended.
                    unsafe {
                        SetMenuItemInfoW(*menu, u32::try_from(id).unwrap_or(0), false, &raw const info)
                    }?;
                }
            }
            Entry::Submenu { text, entries } => {
                let sub = render(entries, commands)?;
                // The parent destroys attached submenus, so hand ownership over.
                let sub = Owned::into_raw(sub);
                append(*menu, MF_STRING | MF_POPUP, sub.0.addr(), Some(text))?;
            }
        }
    }
    Ok(menu)
}

fn append(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: Option<&str>) -> windows::core::Result<()> {
    // A menu takes `&` to underline the letter after it, and `&&` for an `&` itself. Entries hold
    // text as it reads, app names among it: unescaped, `R&D Tool.exe` would show as "RD Tool.exe".
    let text = text.map(|text| HSTRING::from(text.replace('&', "&&")));
    match &text {
        // SAFETY: `menu` is valid; AppendMenuW copies the text.
        Some(text) => unsafe { AppendMenuW(menu, flags, id, text) },
        // SAFETY: `menu` is valid; separators take no text.
        None => unsafe { AppendMenuW(menu, flags, id, None) },
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuStringW, GetSubMenu, MF_BYPOSITION,
    };

    use super::*;

    fn state() -> MenuState {
        MenuState {
            status_lines: vec!["Monitor 1: game.exe · HDR10 · not correcting".into()],
            apps: vec![("game.exe".into(), Some(Correction::Off))],
            paused: false,
            gamma: Gamma::G22,
            auto_hdr: Correction::On,
            autostart: false,
            service_installed: true,
            service_healthy: true,
            helper_running: false,
            updates: Some(UpdateView {
                current: "0.2.0".into(),
                available: None,
                activity: None,
                automatic: true,
            }),
        }
    }

    fn labels(entries: &[Entry]) -> Vec<&str> {
        entries
            .iter()
            .filter_map(|e| match e {
                Entry::Label(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn find<'a>(entries: &'a [Entry], text: &str) -> Option<&'a Entry> {
        entries.iter().find_map(|e| match e {
            Entry::Item { text: t, .. } | Entry::Submenu { text: t, .. } if t == text => Some(e),
            Entry::Submenu { entries, .. } => find(entries, text),
            _ => None,
        })
    }

    #[test]
    fn app_override_submenu_reflects_the_current_choice() {
        let entries = build(&state());
        let Some(Entry::Submenu { entries: choices, .. }) = find(&entries, "game.exe") else { panic!() };
        let checked: Vec<&str> = choices
            .iter()
            .filter_map(|e| match e {
                Entry::Item { text, checked: true, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(checked, ["Never correct"]);
    }

    #[test]
    fn service_entries_follow_its_state() {
        let mut s = state();
        assert!(find(&build(&s), "Uninstall autogamma…").is_some());
        assert!(find(&build(&s), "Repair background service…").is_none());
        s.service_healthy = false;
        assert!(find(&build(&s), "Repair background service…").is_some());
        s.service_installed = false;
        assert!(find(&build(&s), "Set up background service…").is_some());
        assert!(find(&build(&s), "Uninstall autogamma…").is_none());
    }

    #[test]
    fn what_would_start_the_helper_again_is_grayed_while_it_runs() {
        let mut s = state();
        s.updates.as_mut().unwrap().available = Some("0.2.1".parse().unwrap());
        s.service_healthy = false;
        s.helper_running = true;
        let entries = build(&s);
        for text in ["Update to autogamma 0.2.1…", "Repair background service…", "Uninstall autogamma…"]
        {
            assert!(find(&entries, text).is_none(), "{text}");
            assert!(labels(&entries).contains(&text), "{text}");
        }
        assert!(find(&entries, "Pause").is_some(), "the rest as usual");
        s.service_installed = false;
        assert!(labels(&build(&s)).contains(&"Set up background service…"));

        s.helper_running = false;
        assert!(find(&build(&s), "Set up background service…").is_some());
    }

    #[test]
    fn pause_label_toggles() {
        let mut s = state();
        assert!(find(&build(&s), "Pause").is_some());
        s.paused = true;
        assert!(find(&build(&s), "Resume").is_some());
    }

    /// The command of the item labelled `text`.
    fn command(entries: &[Entry], text: &str) -> Command {
        match find(entries, text) {
            Some(Entry::Item { command, .. }) => command.clone(),
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn settings_items_set_what_they_show_rather_than_toggle() {
        // The command runs after the menu closes, against settings that may have changed meanwhile.
        let mut s = state();
        let entries = build(&s);
        assert_eq!(command(&entries, "Pause"), Command::SetPaused(true));
        assert_eq!(command(&entries, "Correct Auto HDR games"), Command::SetAutoHdr(Correction::Off));
        assert_eq!(command(&entries, "Start with Windows"), Command::SetAutostart(true));
        assert_eq!(command(&entries, "Check automatically"), Command::SetUpdateChecks(false));

        s.paused = true;
        s.auto_hdr = Correction::Off;
        s.autostart = true;
        s.updates.as_mut().unwrap().automatic = false;
        let entries = build(&s);
        assert_eq!(command(&entries, "Resume"), Command::SetPaused(false));
        assert_eq!(command(&entries, "Correct Auto HDR games"), Command::SetAutoHdr(Correction::On));
        assert_eq!(command(&entries, "Start with Windows"), Command::SetAutostart(false));
        assert_eq!(command(&entries, "Check automatically"), Command::SetUpdateChecks(true));
    }

    #[test]
    fn an_available_update_is_offered_up_front() {
        let mut s = state();
        assert!(find(&build(&s), "Check now").is_some());
        assert!(
            !build(&s).iter().any(|e| matches!(e, Entry::Item { command: Command::InstallUpdate(_), .. }))
        );

        let updates = s.updates.as_mut().unwrap();
        updates.available = Some("0.2.1".parse().unwrap());
        let entries = build(&s);
        let first_item = entries.iter().find(|e| matches!(e, Entry::Item { .. } | Entry::Submenu { .. }));
        assert!(matches!(first_item, Some(Entry::Item { command: Command::InstallUpdate(_), .. })));
        assert!(find(&entries, "Update to autogamma 0.2.1…").is_some());
        assert!(find(&entries, "What's new in 0.2.1").is_some());
    }

    #[test]
    fn update_activity_replaces_the_actions() {
        let mut s = state();
        let updates = s.updates.as_mut().unwrap();
        updates.available = None;
        updates.activity = Some("Downloading autogamma 0.2.1…".into());
        let entries = build(&s);
        assert!(labels(&entries).contains(&"Downloading autogamma 0.2.1…"));
        assert!(find(&entries, "Check now").is_none());
    }

    #[test]
    fn no_updates_before_setup() {
        let mut s = state();
        s.updates = None;
        assert!(find(&build(&s), "Updates").is_none());
    }

    #[test]
    fn renders_to_a_real_menu() {
        let mut commands = Vec::new();
        let menu = render(&build(&state()), &mut commands).unwrap();
        assert!(!menu.is_invalid());
        assert!(commands.contains(&Command::Exit));
    }

    /// The text Windows holds for each item of `menu` and its submenus, in order.
    fn menu_texts(menu: HMENU) -> Vec<String> {
        // SAFETY: a valid menu.
        let count = unsafe { GetMenuItemCount(Some(menu)) };
        let mut texts = Vec::new();
        for position in 0..count {
            let mut text = [0u16; 256];
            let at = u32::try_from(position).unwrap();
            // SAFETY: a valid menu and position, and a buffer the call fills.
            let len = unsafe { GetMenuStringW(menu, at, Some(&mut text), MF_BYPOSITION) };
            texts.push(String::from_utf16_lossy(&text[..usize::try_from(len).unwrap()]));
            // SAFETY: as above.
            let sub = unsafe { GetSubMenu(menu, position) };
            if !sub.is_invalid() {
                texts.extend(menu_texts(sub));
            }
        }
        texts
    }

    #[test]
    fn a_menu_asked_for_from_the_keyboard_opens_at_the_icon() {
        // The icon at the right end of a taskbar along the bottom of the primary display, and the
        // pointer far from it, on a display to the left of the primary one.
        let icon = RECT { left: 3300, top: 1400, right: 3332, bottom: 1440 };
        let corner = POINT { x: 3300, y: 1400 };
        let away = POINT { x: -1500, y: 600 };
        assert_eq!(menu_point(Activation::Keyboard(corner), away, None), corner, "Enter or Space");
        assert_eq!(menu_point(Activation::ContextMenu, away, Some(icon)), corner, "Shift+F10");
        // A click opens the menu where it always did: at the pointer, which a click puts on the icon.
        let on = POINT { x: 3310, y: 1420 };
        assert_eq!(menu_point(Activation::Pointer, on, Some(icon)), on, "left click");
        assert_eq!(menu_point(Activation::ContextMenu, on, Some(icon)), on, "right click");
        // A notification is clicked away from the icon, and the menu opens there all the same.
        assert_eq!(menu_point(Activation::Pointer, away, Some(icon)), away, "a notification");
        // With nowhere for the icon, as before.
        assert_eq!(menu_point(Activation::ContextMenu, away, None), away);
        // The rectangle's right and bottom edges are outside it.
        let edge = POINT { x: 3332, y: 1420 };
        assert_eq!(menu_point(Activation::ContextMenu, edge, Some(icon)), corner);
    }

    #[test]
    fn an_ampersand_in_an_apps_name_shows_as_written() {
        // A menu takes `&` to underline the letter after it, so `R&D` alone would show as "RD".
        let mut s = state();
        s.status_lines = vec!["Monitor 1: R&D Tool.exe · HDR10 · correcting".into()];
        s.apps = vec![("R&D Tool.exe".into(), None)];
        let mut commands = Vec::new();
        let menu = render(&build(&s), &mut commands).unwrap();
        let texts = menu_texts(*menu);
        for shown in ["Monitor 1: R&&D Tool.exe · HDR10 · correcting", "R&&D Tool.exe"] {
            assert!(texts.iter().any(|text| text == shown), "{shown}: {texts:?}");
        }
        // Our own labels are as they were, and the override names the app as it is.
        for ours in ["Pause", "Always correct", "Open settings file", "Exit"] {
            assert!(texts.iter().any(|text| text == ours), "{ours}: {texts:?}");
        }
        let exe = "R&D Tool.exe".to_owned();
        assert!(commands.contains(&Command::AppOverride { exe, correction: Some(Correction::On) }));
    }
}
