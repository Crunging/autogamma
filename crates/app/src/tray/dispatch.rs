//! Handing events to the tray app one at a time, and opening its menus and dialogs with it released.
//!
//! The app lives on the UI thread in a `RefCell`, which a handler holds while it runs. Two things
//! reach the window procedure meanwhile:
//!
//! - A message sent to the window while an API the handler called waits on another thread or process
//!   (`Shell_NotifyIconW` waiting on Explorer, say): Windows dispatches it during the wait. It waits
//!   in a queue, and is handled as soon as the handler returns, before anything else.
//! - Every message, while a menu or dialog is open: each runs a message loop of its own until it
//!   closes. So none opens inside a handler. The app asks for one, which opens once the handler has
//!   returned, with the app released: messages that arrive while it is open are handled as usual.
//!   How it closed comes back as one more event.

use std::cell::RefCell;
use std::collections::VecDeque;

/// An app that [`Dispatch`] hands events to.
pub(super) trait Handler {
    type Event;
    /// A menu or dialog, ready to open.
    type Modal;

    fn handle(&mut self, event: Self::Event);

    /// Takes the menu or dialog to open now, if one is waiting and none is open. Called after every
    /// round of events.
    fn next_modal(&mut self) -> Option<Self::Modal>;

    /// Opens `modal` and returns, once it has closed, the event that reports how. Runs with the app
    /// released, so it may hand events to the app itself.
    fn open(modal: Self::Modal) -> Self::Event;
}

/// The app, and the events waiting for it.
pub(super) struct Dispatch<A: Handler> {
    app: RefCell<Option<A>>,
    waiting: RefCell<VecDeque<A::Event>>,
}

impl<A: Handler> Dispatch<A> {
    pub(super) const fn new() -> Self {
        Self { app: RefCell::new(None), waiting: RefCell::new(VecDeque::new()) }
    }

    pub(super) fn install(&self, app: A) {
        *self.app.borrow_mut() = Some(app);
    }

    pub(super) fn take(&self) -> Option<A> {
        self.app.borrow_mut().take()
    }

    /// Hands `event` to the app: now, or, if a handler further up this thread's stack holds the app,
    /// as soon as that handler returns. Events wait their turn in the order they came in.
    pub(super) fn deliver(&self, event: A::Event) {
        self.waiting.borrow_mut().push_back(event);
        self.pump();
    }

    /// Runs `f` on the app, then handles what it left waiting (see [`Self::deliver`]). `None`, without
    /// running `f`, when there is no app or a caller further up this thread's stack holds it.
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut A) -> R) -> Option<R> {
        let result = self.app.try_borrow_mut().ok()?.as_mut().map(f);
        self.pump();
        result
    }

    /// Handles the waiting events, then opens the menu or dialog the app asks for, if any, and
    /// repeats until neither is left. Does nothing while a handler further up the stack holds the
    /// app: that handler's own pump picks the events up once it returns.
    fn pump(&self) {
        loop {
            let modal = {
                let Ok(mut held) = self.app.try_borrow_mut() else { return };
                let Some(app) = held.as_mut() else { return };
                loop {
                    // Not in a `while let`: the queue must not stay borrowed while the event is
                    // handled, since the handler can queue more.
                    let next = self.waiting.borrow_mut().pop_front();
                    let Some(event) = next else { break };
                    app.handle(event);
                }
                app.next_modal()
            };
            let Some(modal) = modal else { return };
            let closed = A::open(modal);
            self.waiting.borrow_mut().push_back(closed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for the tray app: logs what it handles, and opens what it is asked to.
    #[derive(Debug, Default)]
    struct Fake {
        log: Vec<String>,
        asked: VecDeque<&'static str>,
        open: bool,
    }

    #[derive(Debug)]
    enum Event {
        Plain(&'static str),
        /// Calls an API that dispatches a message sent to the window before it returns.
        CallsApi,
        Ask(&'static str),
        Closed(&'static str),
    }

    thread_local! {
        static HOST: Dispatch<Fake> = const { Dispatch::new() };
    }

    fn deliver(event: Event) {
        HOST.with(|host| host.deliver(event));
    }

    fn log() -> Vec<String> {
        HOST.with(|host| host.with(|app| app.log.clone())).unwrap()
    }

    impl Handler for Fake {
        type Event = Event;
        type Modal = &'static str;

        fn handle(&mut self, event: Event) {
            match event {
                Event::Plain(name) => self.log.push(name.into()),
                Event::CallsApi => {
                    self.log.push("api called".into());
                    deliver(Event::Plain("sent while the api waited"));
                    self.log.push("api returned".into());
                }
                Event::Ask(modal) => self.asked.push_back(modal),
                Event::Closed(modal) => {
                    self.open = false;
                    self.log.push(format!("{modal} closed"));
                }
            }
        }

        fn next_modal(&mut self) -> Option<&'static str> {
            if self.open {
                return None;
            }
            let modal = self.asked.pop_front()?;
            self.open = true;
            Some(modal)
        }

        fn open(modal: &'static str) -> Event {
            let released = HOST.with(|host| host.with(|app| app.log.push(format!("{modal} open"))));
            assert!(released.is_some(), "{modal} opened while the app was held");
            if modal == "menu" {
                // A timer, and work that finishes and wants a dialog, while the menu is open.
                deliver(Event::Plain("timer"));
                deliver(Event::Ask("dialog"));
            }
            Event::Closed(modal)
        }
    }

    #[test]
    fn an_event_sent_back_while_a_handler_runs_is_handled_once_it_returns() {
        HOST.with(|host| host.install(Fake::default()));
        deliver(Event::CallsApi);
        deliver(Event::Plain("next"));
        assert_eq!(log(), ["api called", "api returned", "sent while the api waited", "next"]);
    }

    #[test]
    fn a_menu_opens_with_the_app_released_and_a_dialog_asked_for_meanwhile_waits_for_it() {
        HOST.with(|host| host.install(Fake::default()));
        deliver(Event::Ask("menu"));
        assert_eq!(
            log(),
            ["menu open", "timer", "menu closed", "dialog open", "dialog closed"],
            "the timer is handled while the menu is open; the dialog opens only once it closed"
        );
    }

    #[test]
    fn events_wait_for_the_app_to_be_installed() {
        deliver(Event::Plain("early"));
        HOST.with(|host| {
            assert!(host.with(|_| ()).is_none(), "no app yet");
            host.install(Fake::default());
        });
        deliver(Event::Plain("late"));
        assert_eq!(log(), ["early", "late"]);
        assert!(HOST.with(Dispatch::take).is_some());
        deliver(Event::Plain("after"));
        assert!(HOST.with(|host| host.with(|_| ())).is_none());
    }
}
