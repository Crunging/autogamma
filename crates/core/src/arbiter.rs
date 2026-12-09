//! Which window owns each display.
//!
//! Gamma correction is per display, but only one window has focus. The focused window owns the
//! display it is on; every other display keeps its last owner for as long as that window is still
//! shown there. So a paused HDR game on the left screen stays uncorrected while you type in Discord
//! on the right one, and Start, Alt-Tab and other shell overlays never take a display over.

use std::collections::HashMap;
use std::hash::Hash;

use crate::{Hwnd, Pid};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Owner {
    pub window: Hwnd,
    pub pid: Pid,
}

/// What has focus right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus<D> {
    /// An ordinary top-level window, on display `display`.
    Window { owner: Owner, display: D },
    /// Transient shell UI (Start, search, Alt-Tab, notifications): leaves ownership alone.
    Transient,
    /// Nothing usable (locked, secure desktop).
    Nothing,
}

#[derive(Clone, Debug)]
pub struct Arbiter<D> {
    owners: HashMap<D, Owner>,
}

impl<D> Default for Arbiter<D> {
    fn default() -> Self {
        Self { owners: HashMap::new() }
    }
}

impl<D: Eq + Hash + Clone> Arbiter<D> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates ownership. `shown_on(owner)` must return the display a window is currently shown on, or
    /// `None` if it is gone, minimized, hidden or cloaked.
    pub fn update(&mut self, focus: Focus<D>, mut shown_on: impl FnMut(&Owner) -> Option<D>) {
        self.owners.retain(|display, owner| shown_on(owner).as_ref() == Some(display));
        if let Focus::Window { owner, display } = focus {
            // A window owns one display at a time.
            self.owners.retain(|_, o| o.window != owner.window);
            self.owners.insert(display, owner);
        }
    }

    #[must_use]
    pub fn owner(&self, display: &D) -> Option<Owner> {
        self.owners.get(display).copied()
    }

    pub fn owners(&self) -> impl Iterator<Item = (&D, &Owner)> {
        self.owners.iter()
    }

    /// Forgets displays not in `displays` (unplugged).
    pub fn retain_displays(&mut self, mut displays: impl FnMut(&D) -> bool) {
        self.owners.retain(|d, _| displays(d));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: Owner = Owner { window: Hwnd(1), pid: Pid(10) };
    const CHAT: Owner = Owner { window: Hwnd(2), pid: Pid(20) };

    #[test]
    fn other_display_keeps_its_owner_while_shown() {
        let mut a = Arbiter::new();
        let mut where_ = HashMap::from([(GAME.window, 'L'), (CHAT.window, 'R')]);
        a.update(Focus::Window { owner: GAME, display: 'L' }, |o| where_.get(&o.window).copied());
        a.update(Focus::Window { owner: CHAT, display: 'R' }, |o| where_.get(&o.window).copied());
        assert_eq!(a.owner(&'L'), Some(GAME));
        assert_eq!(a.owner(&'R'), Some(CHAT));

        where_.remove(&GAME.window); // game minimized
        a.update(Focus::Window { owner: CHAT, display: 'R' }, |o| where_.get(&o.window).copied());
        assert_eq!(a.owner(&'L'), None);
    }

    #[test]
    fn transient_focus_keeps_owners() {
        let mut a = Arbiter::new();
        a.update(Focus::Window { owner: GAME, display: 'L' }, |_| Some('L'));
        a.update(Focus::Transient, |_| Some('L'));
        assert_eq!(a.owner(&'L'), Some(GAME));
    }

    #[test]
    fn window_moving_displays_moves_ownership() {
        let mut a = Arbiter::new();
        a.update(Focus::Window { owner: GAME, display: 'L' }, |_| Some('L'));
        a.update(Focus::Window { owner: GAME, display: 'R' }, |_| Some('R'));
        assert_eq!(a.owner(&'L'), None);
        assert_eq!(a.owner(&'R'), Some(GAME));
    }
}
