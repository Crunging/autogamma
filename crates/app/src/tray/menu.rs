//! The tray menu: a plain model built from app state, rendered to a Win32 popup on demand.

use autogamma_core::policy::Correction;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, GetCursorPos, GetSystemMetrics, HMENU, MENU_ITEM_FLAGS, MENUITEMINFOW,
    MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MFT_RADIOCHECK, MIIM_FTYPE, PostMessageW,
    SM_MENUDROPALIGNMENT, SetForegroundWindow, SetMenuItemInfoW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
};
use windows::core::{HSTRING, Owned};

use crate::config::Gamma;
use crate::win::size_u32;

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
    RemoveService,
    InstallUpdate,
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
    /// One line per managed display (`AW3425DW: game.exe · HDR10 · not correcting`), or a status line.
    pub(super) status_lines: Vec<String>,
    /// Executables currently owning a managed display, with their override.
    pub(super) apps: Vec<(String, Option<Correction>)>,
    pub(super) paused: bool,
    pub(super) gamma: Gamma,
    pub(super) auto_hdr: Correction,
    pub(super) autostart: bool,
    pub(super) service_installed: bool,
    pub(super) service_healthy: bool,
    /// `None` hides updates (nothing is installed to update yet).
    pub(super) updates: Option<UpdateView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UpdateView {
    pub(super) current: String,
    /// A newer release, ready to install.
    pub(super) available: Option<String>,
    /// Checking, downloading or installing, as a status line.
    pub(super) activity: Option<String>,
    pub(super) automatic: bool,
}

#[must_use]
pub(super) fn build(state: &MenuState) -> Vec<Entry> {
    let mut entries: Vec<Entry> = state.status_lines.iter().cloned().map(Entry::Label).collect();
    if let Some(updates) = &state.updates {
        if let Some(activity) = &updates.activity {
            entries.push(Entry::Label(activity.clone()));
        } else if let Some(version) = &updates.available {
            entries.push(Entry::item(format!("Update to autogamma {version}…"), Command::InstallUpdate));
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
            entries.push(Entry::item("Repair background service…", Command::SetupService));
        }
        entries.push(Entry::item("Remove background service…", Command::RemoveService));
    } else {
        entries.push(Entry::item("Set up background service…", Command::SetupService));
    }
    entries.push(Entry::Separator);
    entries.push(Entry::item("Exit", Command::Exit));
    entries
}

/// Shows `entries` at the cursor and returns the chosen command. Blocks in a modal menu loop, so only
/// with the app released (see [`super::dispatch`]).
pub(super) fn show(hwnd: HWND, entries: &[Entry]) -> Option<Command> {
    let mut commands = Vec::new();
    let menu = match render(entries, &mut commands) {
        Ok(menu) => menu,
        Err(e) => {
            tracing::error!("building the tray menu: {e}");
            return None;
        }
    };
    let mut at = POINT::default();
    // SAFETY: valid out pointer.
    let _ = unsafe { GetCursorPos(&raw mut at) };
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
            status_lines: vec!["AW3425DW: game.exe · HDR10 · not correcting".into()],
            apps: vec![("game.exe".into(), Some(Correction::Off))],
            paused: false,
            gamma: Gamma::G22,
            auto_hdr: Correction::On,
            autostart: false,
            service_installed: true,
            service_healthy: true,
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
        assert!(find(&build(&s), "Remove background service…").is_some());
        assert!(find(&build(&s), "Repair background service…").is_none());
        s.service_healthy = false;
        assert!(find(&build(&s), "Repair background service…").is_some());
        s.service_installed = false;
        assert!(find(&build(&s), "Set up background service…").is_some());
        assert!(find(&build(&s), "Remove background service…").is_none());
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
        assert!(!build(&s).iter().any(|e| matches!(e, Entry::Item { command: Command::InstallUpdate, .. })));

        let updates = s.updates.as_mut().unwrap();
        updates.available = Some("0.2.1".into());
        let entries = build(&s);
        let first_item = entries.iter().find(|e| matches!(e, Entry::Item { .. } | Entry::Submenu { .. }));
        assert!(matches!(first_item, Some(Entry::Item { command: Command::InstallUpdate, .. })));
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
    fn an_ampersand_in_an_apps_name_shows_as_written() {
        // A menu takes `&` to underline the letter after it, so `R&D` alone would show as "RD".
        let mut s = state();
        s.status_lines = vec!["AW3425DW: R&D Tool.exe · HDR10 · correcting".into()];
        s.apps = vec![("R&D Tool.exe".into(), None)];
        let mut commands = Vec::new();
        let menu = render(&build(&s), &mut commands).unwrap();
        let texts = menu_texts(*menu);
        for shown in ["AW3425DW: R&&D Tool.exe · HDR10 · correcting", "R&&D Tool.exe"] {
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
