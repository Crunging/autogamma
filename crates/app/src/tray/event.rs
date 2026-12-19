//! What the window's messages mean to the app.

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Power::POWERBROADCAST_SETTING;
use windows::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
use windows::Win32::UI::Shell::{NIN_BALLOONUSERCLICK, NIN_SELECT};
use windows::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC, PBT_POWERSETTINGCHANGE, WM_CLOSE, WM_CONTEXTMENU, WM_DISPLAYCHANGE,
    WM_ENDSESSION, WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT,
    WTS_REMOTE_CONNECT, WTS_SESSION_UNLOCK,
};

use super::menu::Command;
use super::modal::FollowUp;
use super::{
    TIMER_DEADLINE, TIMER_DISPLAYS, TIMER_FADE, TIMER_HEARTBEAT, TIMER_SETTINGS, TIMER_WATCH,
    WM_APP_ANOTHER_INSTANCE, WM_APP_FOCUS, WM_APP_LINK, WM_APP_MONITORS, WM_APP_SETTINGS, WM_APP_STATE,
    WM_APP_TRAY, WM_APP_WORK_DONE,
};
use crate::win::size_u32;

/// `NIN_SELECT | NINF_KEY`: the icon was activated from the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 0x1;

/// Something for the app to handle. Owns everything it needs: the app may handle it after the
/// message that brought it has returned (see [`super::dispatch`]).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// The icon was clicked, activated from the keyboard, or its notification clicked.
    IconClicked,
    /// The service's state changed.
    StateChanged,
    /// Focus or a window's placement changed.
    FocusChanged,
    /// The service link's status changed.
    LinkChanged,
    /// A worker thread finished.
    WorkDone,
    /// A second copy was started, and left.
    AnotherInstance,
    /// A monitor's stored settings changed: its SDR content brightness, most likely.
    MonitorsChanged,
    /// Something in the settings folder changed.
    SettingsTouched,
    /// The settings folder has been quiet since it last changed: whoever saved the file is done.
    SettingsSaved,
    Heartbeat,
    /// A decision deadline passed.
    Deadline,
    /// A close check of the displays is due (see [`super::watch`]).
    CloseCheck,
    /// The next step of a correction fading on or off is due.
    FadeStep,
    /// The displays have settled after display events.
    DisplaysSettled,
    /// Topology, resolution, HDR or SDR white level changed.
    DisplaysChanged,
    /// The system resumed from sleep or hibernation.
    Resumed,
    /// The session display's new power state (`GUID_SESSION_DISPLAY_STATUS`).
    DisplayPower(u32),
    /// The session was unlocked or connected to.
    Unlocked,
    /// Something asked the window to close.
    Close,
    /// The session is ending.
    EndSession,
    /// Explorer started again: the icon is gone.
    TaskbarCreated,
    /// The menu closed, with the command chosen from it, if any.
    MenuClosed(Option<Command>),
    /// A dialog closed, with what its answer leads to, if anything.
    DialogClosed(Option<FollowUp>),
}

impl Event {
    /// The event a window message brings, if any. `taskbar_created` is the registered
    /// `TaskbarCreated` message. Everything is read from `lparam` now: some messages point it at
    /// memory that is valid only while they are dispatched.
    pub(super) fn from_message(
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        taskbar_created: u32,
    ) -> Option<Self> {
        let event = match msg {
            WM_APP_TRAY => {
                // NOTIFYICON_VERSION_4: the event is in the low word of lParam.
                let event = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
                if ![WM_CONTEXTMENU, NIN_SELECT, NIN_KEYSELECT, NIN_BALLOONUSERCLICK].contains(&event) {
                    return None;
                }
                Self::IconClicked
            }
            WM_APP_STATE => Self::StateChanged,
            WM_APP_FOCUS => Self::FocusChanged,
            WM_APP_LINK => Self::LinkChanged,
            WM_APP_WORK_DONE => Self::WorkDone,
            WM_APP_ANOTHER_INSTANCE => Self::AnotherInstance,
            WM_APP_MONITORS => Self::MonitorsChanged,
            WM_APP_SETTINGS => Self::SettingsTouched,
            WM_TIMER => match wparam.0 {
                TIMER_HEARTBEAT => Self::Heartbeat,
                TIMER_DEADLINE => Self::Deadline,
                TIMER_DISPLAYS => Self::DisplaysSettled,
                TIMER_WATCH => Self::CloseCheck,
                TIMER_SETTINGS => Self::SettingsSaved,
                TIMER_FADE => Self::FadeStep,
                _ => return None,
            },
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => Self::DisplaysChanged,
            WM_POWERBROADCAST => match u32::try_from(wparam.0).unwrap_or(0) {
                PBT_APMRESUMEAUTOMATIC => Self::Resumed,
                PBT_POWERSETTINGCHANGE => Self::DisplayPower(session_display_state(lparam)?),
                _ => return None,
            },
            WM_WTSSESSION_CHANGE => {
                let event = u32::try_from(wparam.0).unwrap_or(0);
                if ![WTS_SESSION_UNLOCK, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT].contains(&event) {
                    return None;
                }
                Self::Unlocked
            }
            WM_CLOSE => Self::Close,
            WM_ENDSESSION if wparam.0 != 0 => Self::EndSession,
            m if m == taskbar_created && m != 0 => Self::TaskbarCreated,
            _ => return None,
        };
        Some(event)
    }

    /// What the logs call this event as the cause of a change: which of them the app acts on, and
    /// above all whether the heartbeat was the first to find something a notice should have brought.
    pub(super) const fn cause(&self) -> &'static str {
        match self {
            Self::IconClicked => "icon",
            Self::StateChanged => "state",
            Self::FocusChanged => "focus",
            Self::LinkChanged => "link",
            Self::WorkDone => "work",
            Self::AnotherInstance => "instance",
            Self::MonitorsChanged => "monitors",
            Self::SettingsTouched | Self::SettingsSaved => "settings",
            Self::Heartbeat => "heartbeat",
            Self::Deadline => "deadline",
            Self::CloseCheck => "watch",
            Self::FadeStep => "fade",
            Self::DisplaysSettled | Self::DisplaysChanged => "displays",
            Self::Resumed => "resume",
            Self::DisplayPower(_) => "power",
            Self::Unlocked => "unlock",
            Self::Close | Self::EndSession => "leaving",
            Self::TaskbarCreated => "taskbar",
            Self::MenuClosed(_) => "menu",
            Self::DialogClosed(_) => "dialog",
        }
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

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_APMSUSPEND, WM_MOUSEMOVE, WM_QUERYENDSESSION, WTS_SESSION_LOCK,
    };
    use windows::core::GUID;

    use super::*;

    const TASKBAR_CREATED: u32 = 0xC123;

    fn event(msg: u32, wparam: usize, lparam: isize) -> Option<Event> {
        Event::from_message(msg, WPARAM(wparam), LPARAM(lparam), TASKBAR_CREATED)
    }

    /// A `PBT_POWERSETTINGCHANGE` for `setting` carrying the DWORD `state`, as Windows lays it out.
    fn power_setting(setting: GUID, state: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&setting.data1.to_le_bytes());
        bytes.extend_from_slice(&setting.data2.to_le_bytes());
        bytes.extend_from_slice(&setting.data3.to_le_bytes());
        bytes.extend_from_slice(&setting.data4);
        bytes.extend_from_slice(&size_u32::<u32>().to_le_bytes());
        bytes.extend_from_slice(&state.to_le_bytes());
        bytes
    }

    fn power_setting_event(setting: GUID, state: u32) -> Option<Event> {
        let bytes = power_setting(setting, state);
        let lparam = bytes.as_ptr().expose_provenance().cast_signed();
        event(WM_POWERBROADCAST, PBT_POWERSETTINGCHANGE as usize, lparam)
    }

    #[test]
    fn the_icon_opens_the_menu_on_a_click_or_from_the_keyboard() {
        // NOTIFYICON_VERSION_4 puts the icon's id in the high word.
        let tray = |what: u32| event(WM_APP_TRAY, 0, (1 << 16) | isize::try_from(what).unwrap());
        for opens in [WM_CONTEXTMENU, NIN_SELECT, NIN_KEYSELECT, NIN_BALLOONUSERCLICK] {
            assert_eq!(tray(opens), Some(Event::IconClicked), "{opens:#x}");
        }
        assert_eq!(tray(WM_MOUSEMOVE), None);
    }

    #[test]
    fn timers_are_told_apart_by_id() {
        assert_eq!(event(WM_TIMER, TIMER_HEARTBEAT, 0), Some(Event::Heartbeat));
        assert_eq!(event(WM_TIMER, TIMER_DEADLINE, 0), Some(Event::Deadline));
        assert_eq!(event(WM_TIMER, TIMER_DISPLAYS, 0), Some(Event::DisplaysSettled));
        assert_eq!(event(WM_TIMER, TIMER_WATCH, 0), Some(Event::CloseCheck));
        assert_eq!(event(WM_TIMER, TIMER_SETTINGS, 0), Some(Event::SettingsSaved));
        assert_eq!(event(WM_TIMER, TIMER_FADE, 0), Some(Event::FadeStep));
        assert_eq!(event(WM_TIMER, 99, 0), None);
    }

    #[test]
    fn the_display_power_state_is_read_while_the_message_is_dispatched() {
        assert_eq!(power_setting_event(GUID_SESSION_DISPLAY_STATUS, 0), Some(Event::DisplayPower(0)));
        assert_eq!(power_setting_event(GUID_SESSION_DISPLAY_STATUS, 1), Some(Event::DisplayPower(1)));
        assert_eq!(power_setting_event(GUID::from_u128(0x1234), 1), None, "another setting");
        assert_eq!(event(WM_POWERBROADCAST, PBT_POWERSETTINGCHANGE as usize, 0), None);
        assert_eq!(event(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC as usize, 0), Some(Event::Resumed));
        assert_eq!(event(WM_POWERBROADCAST, PBT_APMSUSPEND as usize, 0), None);
    }

    #[test]
    fn session_messages() {
        assert_eq!(event(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 7), Some(Event::Unlocked));
        assert_eq!(event(WM_WTSSESSION_CHANGE, WTS_REMOTE_CONNECT as usize, 7), Some(Event::Unlocked));
        assert_eq!(event(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize, 7), None);
        assert_eq!(event(WM_ENDSESSION, 1, 0), Some(Event::EndSession));
        assert_eq!(event(WM_ENDSESSION, 0, 0), None, "the session goes on");
        assert_eq!(event(WM_QUERYENDSESSION, 0, 0), None);
        assert_eq!(event(WM_CLOSE, 0, 0), Some(Event::Close));
    }

    #[test]
    fn display_changes_keep_nothing_of_lparam() {
        let area = windows::core::HSTRING::from("ImmersiveColorSet");
        let lparam = area.as_ptr().expose_provenance().cast_signed();
        assert_eq!(event(WM_SETTINGCHANGE, 0, lparam), Some(Event::DisplaysChanged));
        assert_eq!(event(WM_DISPLAYCHANGE, 32, 0x0438_0780), Some(Event::DisplaysChanged));
    }

    #[test]
    fn notices_from_the_watching_thread() {
        assert_eq!(event(WM_APP_MONITORS, 0, 0), Some(Event::MonitorsChanged));
        assert_eq!(event(WM_APP_SETTINGS, 0, 0), Some(Event::SettingsTouched));
    }

    #[test]
    fn taskbar_created_only_once_registered() {
        assert_eq!(event(TASKBAR_CREATED, 0, 0), Some(Event::TaskbarCreated));
        assert_eq!(Event::from_message(0, WPARAM(0), LPARAM(0), 0), None, "WM_NULL, before registering");
    }
}
