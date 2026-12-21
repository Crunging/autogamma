//! The tray's menu and dialogs: which one opens next, and what an answer leads to.
//!
//! One is open at a time. Dialogs wait their turn in the order they were asked for, and a follow-up
//! to an answer runs against the app as it is once the dialog closes, however long it stayed open.
//! A click on the icon while anything is open or about to open opens no menu, and nor does the click
//! on the icon that closed the menu.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use windows::Win32::UI::WindowsAndMessaging::{
    IDOK, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND,
    MB_TOPMOST, MB_YESNO, MESSAGEBOX_RESULT, MESSAGEBOX_STYLE,
};

use autogamma_release::Version;

use super::menu::Activation;

/// For how long after the menu closes with nothing chosen a click on the icon is the click that closed
/// it. A click outside the menu closes it as the button goes down and is then passed on, and the shell
/// reports a click on the icon once the button is back up: by then the menu is gone, and would open
/// again. A click that chooses an item is on the menu, not the icon. Windows' default double-click
/// time, far longer than a click takes.
const CLOSING_CLICK: Duration = Duration::from_millis(500);

/// A message box.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Dialog {
    /// Something failed. There is only OK.
    Error(String),
    /// A warning before `then`, which OK goes ahead with.
    Confirm { text: String, then: FollowUp },
    /// A question that Yes answers with `then`.
    Ask { text: String, then: FollowUp },
}

/// What answering a dialog can lead to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FollowUp {
    Uninstall,
    /// The release the dialog offered.
    InstallUpdate(Version),
    SetupService,
}

impl Dialog {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Error(text) | Self::Confirm { text, .. } | Self::Ask { text, .. } => text,
        }
    }

    /// Always in front of every other window. A dialog often follows a Windows permission prompt,
    /// after which this process may not take the foreground, and one that opens behind another window
    /// has no taskbar button to find it by.
    pub(super) fn style(&self) -> MESSAGEBOX_STYLE {
        let kind = match self {
            Self::Error(_) => MB_OK | MB_ICONERROR,
            Self::Confirm { .. } => MB_OKCANCEL | MB_ICONWARNING,
            Self::Ask { .. } => MB_YESNO | MB_ICONINFORMATION,
        };
        kind | MB_SETFOREGROUND | MB_TOPMOST
    }

    /// What `answer` leads to: the follow-up for OK or Yes, nothing for any other answer. That
    /// includes 0, from a dialog that could not open or went away with the window.
    pub(super) fn follow_up(&self, answer: MESSAGEBOX_RESULT) -> Option<FollowUp> {
        match self {
            Self::Error(_) => None,
            Self::Confirm { then, .. } => (answer == IDOK).then_some(*then),
            Self::Ask { then, .. } => (answer == IDYES).then_some(*then),
        }
    }
}

/// A menu or dialog the app asked for.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Modal {
    /// Built from the app's state when it opens, not when it was asked for; where it opens follows
    /// from how the icon was activated.
    Menu(Activation),
    Dialog(Dialog),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Menu,
    Dialog,
}

/// The menu and dialogs waiting to open, and the one open.
#[derive(Debug, Default)]
pub(super) struct Modals {
    waiting: VecDeque<Modal>,
    open: Option<Kind>,
    /// When the menu last closed with nothing chosen.
    menu_dismissed: Option<Instant>,
}

impl Modals {
    /// The icon was activated at `now`: the menu opens next, unless something is open or about to
    /// open. A click while the menu is open, or as it has just closed (see [`CLOSING_CLICK`]), is the
    /// click that closes it. Not a key: keys go to the menu while it is open.
    pub(super) fn menu(&mut self, activation: Activation, now: Instant) {
        let closing = !matches!(activation, Activation::Keyboard(_))
            && self.menu_dismissed.is_some_and(|at| now.saturating_duration_since(at) < CLOSING_CLICK);
        if self.open.is_none() && self.waiting.is_empty() && !closing {
            self.waiting.push_back(Modal::Menu(activation));
        }
    }

    /// `dialog` opens once everything asked for before it has closed.
    pub(super) fn dialog(&mut self, dialog: Dialog) {
        self.waiting.push_back(Modal::Dialog(dialog));
    }

    pub(super) fn dialog_open(&self) -> bool {
        self.open == Some(Kind::Dialog)
    }

    /// Takes what opens now: the oldest waiting, unless one is open. It counts as open until
    /// [`Self::closed`].
    pub(super) fn next(&mut self) -> Option<Modal> {
        if self.open.is_some() {
            return None;
        }
        let next = self.waiting.pop_front()?;
        self.open = Some(match next {
            Modal::Menu(_) => Kind::Menu,
            Modal::Dialog(_) => Kind::Dialog,
        });
        Some(next)
    }

    /// The menu or dialog that was open has closed: a menu `dismissed` at that moment if nothing was
    /// chosen from it, as a click elsewhere closes it (see [`CLOSING_CLICK`]).
    pub(super) fn closed(&mut self, dismissed: Option<Instant>) {
        if self.open.take() == Some(Kind::Menu) {
            self.menu_dismissed = dismissed;
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDNO};

    use super::*;

    const CLICK: Activation = Activation::Pointer;
    const NEWER: Version = Version { major: 9, minor: 0, patch: 0 };

    fn error(text: &str) -> Dialog {
        Dialog::Error(text.into())
    }

    #[test]
    fn one_menu_opens_however_often_the_icon_is_clicked() {
        let mut modals = Modals::default();
        let t = Instant::now();
        modals.menu(CLICK, t);
        modals.menu(CLICK, t);
        assert_eq!(modals.next(), Some(Modal::Menu(CLICK)));
        modals.menu(CLICK, t);
        assert_eq!(modals.next(), None, "the menu is open");
        modals.closed(Some(t));
        assert_eq!(modals.next(), None, "the clicks while it was open asked for nothing");
    }

    #[test]
    fn the_click_on_the_icon_that_closes_the_menu_does_not_open_it_again() {
        let ms = Duration::from_millis;
        let mut modals = Modals::default();
        let t = Instant::now();
        modals.menu(CLICK, t);
        assert_eq!(modals.next(), Some(Modal::Menu(CLICK)));
        // The menu closes as the button goes down on the icon, and the shell reports the click on the
        // icon once it is back up.
        modals.closed(Some(t));
        modals.menu(CLICK, t + ms(150));
        modals.menu(Activation::ContextMenu, t + ms(150));
        assert_eq!(modals.next(), None, "a left or right click");
        // A key is never that click, and a click once that one is over is a new one.
        let key = Activation::Keyboard(POINT { x: 3300, y: 1400 });
        modals.menu(key, t + ms(200));
        assert_eq!(modals.next(), Some(Modal::Menu(key)));
        modals.closed(Some(t + ms(300)));
        modals.menu(CLICK, t + ms(300) + CLOSING_CLICK);
        assert_eq!(modals.next(), Some(Modal::Menu(CLICK)));
    }

    #[test]
    fn a_click_on_the_icon_right_after_choosing_an_item_opens_the_menu() {
        let ms = Duration::from_millis;
        let mut modals = Modals::default();
        let t = Instant::now();
        modals.menu(CLICK, t);
        assert_eq!(modals.next(), Some(Modal::Menu(CLICK)));
        // Pause, chosen with a click on the menu, then the icon clicked again to see it took.
        modals.closed(None);
        modals.menu(CLICK, t + ms(150));
        assert_eq!(modals.next(), Some(Modal::Menu(CLICK)));
    }

    #[test]
    fn dialogs_open_one_at_a_time_in_order() {
        let mut modals = Modals::default();
        modals.dialog(error("first"));
        modals.dialog(error("second"));
        assert_eq!(modals.next(), Some(Modal::Dialog(error("first"))));
        modals.dialog(error("third"));
        assert_eq!(modals.next(), None);
        for text in ["second", "third"] {
            modals.closed(None);
            assert_eq!(modals.next(), Some(Modal::Dialog(error(text))));
        }
        modals.closed(None);
        assert_eq!(modals.next(), None);
    }

    #[test]
    fn a_click_while_a_dialog_is_open_or_waiting_opens_no_menu() {
        let mut modals = Modals::default();
        let t = Instant::now();
        modals.dialog(error("waiting"));
        modals.menu(CLICK, t);
        assert_eq!(modals.next(), Some(Modal::Dialog(error("waiting"))));
        assert!(modals.dialog_open());
        modals.menu(CLICK, t);
        modals.closed(None);
        assert!(!modals.dialog_open());
        assert_eq!(modals.next(), None);
    }

    #[test]
    fn a_dialog_asked_for_while_the_menu_is_open_opens_after_it() {
        let mut modals = Modals::default();
        let t = Instant::now();
        modals.menu(CLICK, t);
        assert_eq!(modals.next(), Some(Modal::Menu(CLICK)));
        assert!(!modals.dialog_open());
        modals.dialog(error("from a worker"));
        assert_eq!(modals.next(), None);
        modals.closed(Some(t));
        assert_eq!(modals.next(), Some(Modal::Dialog(error("from a worker"))));
    }

    #[test]
    fn every_dialog_opens_in_front_of_other_windows() {
        let dialogs = [
            error("failed"),
            Dialog::Confirm { text: "Uninstall?".into(), then: FollowUp::Uninstall },
            // The one that follows a declined permission prompt, which was found under other windows.
            Dialog::Ask { text: "Set it up now?".into(), then: FollowUp::SetupService },
        ];
        for dialog in dialogs {
            let style = dialog.style();
            assert!(style.contains(MB_SETFOREGROUND), "{dialog:?}");
            assert!(style.contains(MB_TOPMOST), "{dialog:?}");
        }
        // The buttons and the icon are still each dialog's own.
        assert!(error("failed").style().contains(MB_ICONERROR));
        assert_eq!(error("failed").style().0 & 0xF, MB_OK.0);
        let ask = Dialog::Ask { text: "Update now?".into(), then: FollowUp::InstallUpdate(NEWER) };
        assert_eq!(ask.style().0 & 0xF, MB_YESNO.0);
    }

    #[test]
    fn only_ok_or_yes_leads_anywhere() {
        let confirm = Dialog::Confirm { text: "Uninstall?".into(), then: FollowUp::Uninstall };
        assert_eq!(confirm.follow_up(IDOK), Some(FollowUp::Uninstall));
        assert_eq!(confirm.follow_up(IDCANCEL), None);
        assert_eq!(confirm.follow_up(MESSAGEBOX_RESULT(0)), None, "closed with the window");

        let ask = Dialog::Ask { text: "Update now?".into(), then: FollowUp::InstallUpdate(NEWER) };
        assert_eq!(ask.follow_up(IDYES), Some(FollowUp::InstallUpdate(NEWER)));
        assert_eq!(ask.follow_up(IDNO), None);
        assert_eq!(ask.follow_up(IDOK), None);

        assert_eq!(error("failed").follow_up(IDOK), None);
    }
}
