//! The tray's menu and dialogs: which one opens next, and what an answer leads to.
//!
//! One is open at a time. Dialogs wait their turn in the order they were asked for, and a follow-up
//! to an answer runs against the app as it is once the dialog closes, however long it stayed open.
//! A click on the icon while anything is open or about to open opens no menu.

use std::collections::VecDeque;

use windows::Win32::UI::WindowsAndMessaging::{
    IDOK, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND,
    MB_TOPMOST, MB_YESNO, MESSAGEBOX_RESULT, MESSAGEBOX_STYLE,
};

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
    InstallUpdate,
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
    /// Built from the app's state when it opens, not when it was asked for.
    Menu,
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
}

impl Modals {
    /// The icon was clicked: the menu opens next, unless something is open or about to open. A click
    /// while the menu is open is the click that closes it.
    pub(super) fn menu(&mut self) {
        if self.open.is_none() && self.waiting.is_empty() {
            self.waiting.push_back(Modal::Menu);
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
            Modal::Menu => Kind::Menu,
            Modal::Dialog(_) => Kind::Dialog,
        });
        Some(next)
    }

    /// The menu or dialog that was open has closed.
    pub(super) fn closed(&mut self) {
        self.open = None;
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDNO};

    use super::*;

    fn error(text: &str) -> Dialog {
        Dialog::Error(text.into())
    }

    #[test]
    fn one_menu_opens_however_often_the_icon_is_clicked() {
        let mut modals = Modals::default();
        modals.menu();
        modals.menu();
        assert_eq!(modals.next(), Some(Modal::Menu));
        modals.menu();
        assert_eq!(modals.next(), None, "the menu is open");
        modals.closed();
        assert_eq!(modals.next(), None, "the clicks while it was open asked for nothing");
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
            modals.closed();
            assert_eq!(modals.next(), Some(Modal::Dialog(error(text))));
        }
        modals.closed();
        assert_eq!(modals.next(), None);
    }

    #[test]
    fn a_click_while_a_dialog_is_open_or_waiting_opens_no_menu() {
        let mut modals = Modals::default();
        modals.dialog(error("waiting"));
        modals.menu();
        assert_eq!(modals.next(), Some(Modal::Dialog(error("waiting"))));
        assert!(modals.dialog_open());
        modals.menu();
        modals.closed();
        assert!(!modals.dialog_open());
        assert_eq!(modals.next(), None);
    }

    #[test]
    fn a_dialog_asked_for_while_the_menu_is_open_opens_after_it() {
        let mut modals = Modals::default();
        modals.menu();
        assert_eq!(modals.next(), Some(Modal::Menu));
        assert!(!modals.dialog_open());
        modals.dialog(error("from a worker"));
        assert_eq!(modals.next(), None);
        modals.closed();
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
        let ask = Dialog::Ask { text: "Update now?".into(), then: FollowUp::InstallUpdate };
        assert_eq!(ask.style().0 & 0xF, MB_YESNO.0);
    }

    #[test]
    fn only_ok_or_yes_leads_anywhere() {
        let confirm = Dialog::Confirm { text: "Uninstall?".into(), then: FollowUp::Uninstall };
        assert_eq!(confirm.follow_up(IDOK), Some(FollowUp::Uninstall));
        assert_eq!(confirm.follow_up(IDCANCEL), None);
        assert_eq!(confirm.follow_up(MESSAGEBOX_RESULT(0)), None, "closed with the window");

        let ask = Dialog::Ask { text: "Update now?".into(), then: FollowUp::InstallUpdate };
        assert_eq!(ask.follow_up(IDYES), Some(FollowUp::InstallUpdate));
        assert_eq!(ask.follow_up(IDNO), None);
        assert_eq!(ask.follow_up(IDOK), None);

        assert_eq!(error("failed").follow_up(IDOK), None);
    }
}
