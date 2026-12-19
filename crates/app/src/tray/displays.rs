//! Deciding and applying: what each managed display shows, and the gamma ramp it gets.

use std::time::{Duration, Instant};

use autogamma_core::arbiter::Owner;
use autogamma_core::policy::Correction;
use autogamma_core::resolve::Desktop;
use autogamma_display::{Display, DisplayId, Rect, active_displays};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use super::settle::{self, DisplayEvent};
use super::{App, TIMER_DEADLINE, TIMER_DISPLAYS, TIMER_FADE, TIMER_WATCH, outage};
use crate::controller::Assessment;
use crate::corrector::FADE_STEP;
use crate::live::LiveEnvironment;

/// What the fade experiment keeps between events (see [`super::FADE_ENV`]).
#[derive(Debug)]
pub(super) struct FadeExperiment {
    /// Start fading at the first sign that a decision will change, not once it is made.
    early: bool,
    /// The displays whose correction is fading toward a decision not yet made.
    leaning: Vec<DisplayId>,
    /// The displays that the window their decision rests on filled when it was last in front: a
    /// fullscreen game or video.
    filled: Vec<DisplayId>,
}

impl FadeExperiment {
    pub(super) const fn new(early: bool) -> Self {
        Self { early, leaning: Vec::new(), filled: Vec::new() }
    }
}

impl App {
    pub(super) fn evaluate(&mut self) {
        let now = autogamma_etw::now();
        let replica = self.shared.replica();
        if !replica.synced() {
            drop(replica);
            if self.outage.should_release(Instant::now()) {
                self.release_for_outage();
            }
            self.assessments.clear();
            self.refresh_shell_icon();
            return;
        }
        self.outage.end();
        if replica.snapshots() != self.snapshots {
            self.snapshots = replica.snapshots();
            self.controller.state_replaced();
        }
        let env = LiveEnvironment { desktop: &self.desktop, displays: &self.displays };
        let assessments = self.controller.tick(
            &env,
            replica.state(),
            replica.video(),
            &self.config.policy,
            &self.managed,
            now,
        );
        drop(replica);

        if !self.config.paused {
            for a in assessments.iter().filter(|a| a.changed) {
                self.apply(a);
            }
            if self.fade.as_ref().is_some_and(|fade| fade.early) {
                for a in &assessments {
                    self.lean(a);
                }
            }
        }
        self.note_filled(&assessments);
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
        let gradual = self.may_fade(&a.display, stable.owner);
        // The decision has caught up with whatever the display was leaning toward.
        if let Some(fade) = &mut self.fade {
            fade.leaning.retain(|id| *id != a.display);
        }
        let applied = if gradual {
            self.corrector.fade_to(screen, correction, Instant::now())
        } else {
            self.corrector.apply(screen, correction).map(|()| false)
        };
        match applied {
            Ok(fading) => {
                tracing::info!(
                    display = screen.friendly_name,
                    app = stable.exe.as_deref().unwrap_or("-"),
                    mode = %stable.mode,
                    %correction,
                    reason = stable.decision.reason.label(),
                    "applied",
                );
                if fading {
                    self.set_timer(TIMER_FADE, Some(FADE_STEP));
                }
            }
            Err(e) => {
                tracing::warn!(display = screen.friendly_name, "applying {correction}: {e}");
                self.controller.reissue(&a.display);
            }
        }
    }

    /// The fade experiment's early start: a display whose verdict is waiting out its hold starts
    /// fading toward what its correction becomes if the verdict holds, and fades back if it does
    /// not. The decision itself is made when it always was.
    fn lean(&mut self, a: &Assessment<DisplayId>) {
        let Some(issued) = self.controller.issued(&a.display) else { return };
        let want = a.pending.unwrap_or(issued);
        let leaning = self.fade.as_ref().is_some_and(|fade| fade.leaning.contains(&a.display));
        if (want != issued) == leaning {
            return;
        }
        // Nothing leans toward a change a fullscreen window brings: that one shows at once.
        if !leaning && !self.may_fade(&a.display, a.owner) {
            return;
        }
        if let Some(fade) = &mut self.fade {
            fade.leaning.retain(|id| *id != a.display);
        }
        let Some(screen) = self.displays.iter().find(|d| d.id == a.display) else { return };
        match self.corrector.fade_to(screen, want, Instant::now()) {
            Ok(fading) => {
                tracing::debug!(display = screen.friendly_name, toward = %want, back = leaning, "leaning");
                if !leaning && let Some(fade) = &mut self.fade {
                    fade.leaning.push(a.display.clone());
                }
                if fading {
                    self.set_timer(TIMER_FADE, Some(FADE_STEP));
                }
            }
            Err(e) => tracing::debug!(display = screen.friendly_name, "leaning toward {want}: {e}"),
        }
    }

    /// Whether a change of `display`'s correction may be faded: the experiment is on, and neither
    /// `owner` (the window in front there now) nor the window the decision in force rests on fills
    /// the display. A fullscreen game or video coming or going changes the whole screen at once,
    /// and the correction changes with it.
    fn may_fade(&self, display: &DisplayId, owner: Option<Owner>) -> bool {
        self.fade.as_ref().is_some_and(|fade| !fade.filled.contains(display)) && !self.fills(owner, display)
    }

    /// Whether `owner`'s window covers all of `display`.
    fn fills(&self, owner: Option<Owner>, display: &DisplayId) -> bool {
        let (Some(owner), Some(screen)) = (owner, self.displays.iter().find(|d| d.id == *display)) else {
            return false;
        };
        self.desktop.client_size(owner.window).is_some_and(|client| covers(client, screen.rect))
    }

    /// Notes, for the fade experiment, which displays are filled by the window their decision rests
    /// on. Only while that window is the one in front: once another takes over, what was noted
    /// stands until the decision follows, so leaving a fullscreen game counts as a fullscreen change.
    fn note_filled(&mut self, assessments: &[Assessment<DisplayId>]) {
        if self.fade.is_none() {
            return;
        }
        let seen: Vec<(&DisplayId, bool)> = assessments
            .iter()
            .filter(|a| a.stable.as_ref().is_some_and(|stable| stable.owner == a.owner))
            .map(|a| (&a.display, self.fills(a.owner, &a.display)))
            .collect();
        if let Some(fade) = &mut self.fade {
            for (display, fills) in seen {
                fade.filled.retain(|id| id != display);
                if fills {
                    fade.filled.push(display.clone());
                }
            }
        }
    }

    /// The next step of every correction that is fading on or off.
    pub(super) fn fade_step(&mut self) {
        self.kill_timer(TIMER_FADE);
        let (failed, wait) = self.corrector.step(Instant::now());
        for (id, e) in failed {
            tracing::warn!(display = %id, "finishing a fade: {e}");
            self.controller.reissue(&id);
        }
        if wait.is_none() {
            self.refresh_shell_icon();
        }
        self.set_timer(TIMER_FADE, wait);
    }

    /// Notes a display event and (re)starts the wait for the displays to settle.
    pub(super) fn display_event(&mut self, event: DisplayEvent) {
        if self.settle.note(event, Instant::now()) {
            let wait = u32::try_from(settle::SETTLE.as_millis()).unwrap_or(u32::MAX);
            // SAFETY: our window.
            unsafe { SetTimer(Some(self.hwnd), TIMER_DISPLAYS, wait, None) };
        }
    }

    /// Takes the correction off every managed display that has just left HDR, without waiting for
    /// the displays to settle: a correction made for a PQ signal wrecks an SDR one. The settled
    /// refresh does the rest. Each cached entry is marked SDR, so `managed` stays what the cache
    /// implies and HDR coming back before then still reads as a change.
    pub(super) fn release_displays_leaving_hdr(&mut self) {
        let fresh = match active_displays() {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::debug!("enumerating displays: {e}");
                return;
            }
        };
        let left: Vec<&Display> = left_hdr(&self.managed, &fresh).collect();
        if left.is_empty() {
            return;
        }
        for screen in left {
            tracing::info!(display = screen.friendly_name, "HDR turned off; restoring identity");
            if let Err(e) = self.corrector.release(screen) {
                tracing::warn!(display = screen.friendly_name, "restoring identity: {e}");
            }
            self.managed.retain(|id| *id != screen.id);
            if let Some(cached) = self.displays.iter_mut().find(|d| d.id == screen.id) {
                cached.hdr = false;
            }
        }
        self.evaluate();
    }

    /// The displays have settled after a display event: re-read them, and after a wake, unlock or
    /// display power-on write every correction again. A display that ignored writes meanwhile may
    /// take them now, so retries start over.
    pub(super) fn settle_displays(&mut self) {
        let reassert = self.settle.settled();
        self.corrector.restart_retries();
        self.refresh_displays(false);
        if reassert {
            let shown = self.corrector.reassert();
            tracing::info!(shown, "re-applied gamma ramps after the displays woke");
        }
    }

    /// Re-reads the displays and, if they changed (or `force`, after a settings change), recomputes which
    /// ones are managed.
    pub(super) fn refresh_displays(&mut self, force: bool) {
        match active_displays() {
            Ok(fresh) => self.adopt_displays(fresh, force),
            Err(e) => tracing::warn!("enumerating displays: {e}"),
        }
    }

    /// Switches to the displays as just read if they changed (or `force`).
    fn adopt_displays(&mut self, fresh: Vec<Display>, force: bool) {
        if !force && fresh == self.displays {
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

    /// Follows SDR white levels that moved, when nothing else about the displays did: each display
    /// whose correction is on gets the one for its new level. Nothing is decided again, and nothing
    /// is written where the correction is off, so a slider being dragged costs one write a check
    /// and no more log than debugging asks for.
    fn follow_white_levels(&mut self, fresh: Vec<Display>) {
        for (known, fresh) in self.displays.iter_mut().zip(fresh) {
            if *known == fresh {
                continue;
            }
            tracing::debug!(
                display = fresh.friendly_name,
                nits = fresh.sdr_white_nits,
                "SDR white level changed"
            );
            *known = fresh;
            self.watch.level_followed();
            // By the decision, not by what the display shows: a correction still being retried
            // there is retried for the new level.
            if !self.config.paused
                && self.controller.issued(&known.id) == Some(Correction::On)
                && let Err(e) = self.corrector.follow_white_level(known)
            {
                tracing::warn!(display = known.friendly_name, "applying {}: {e}", Correction::On);
                self.controller.reissue(&known.id);
            }
        }
    }

    /// Puts back every correction something else replaced. Returns whether there was one.
    ///
    /// Not on a display whose correction is on and about to come off: a native HDR game coming to
    /// the front is also when Windows resets the ramp, and the correction put back would darken the
    /// game until its verdict has held long enough to take it off again. And on no display just
    /// after a monitor's settings changed (see [`super::watch`]). A correction that would not come
    /// off is retried all the same.
    pub(super) fn restore_ramps(&mut self) -> bool {
        let quiet = !self.watch.may_restore(Instant::now());
        let (assessments, controller) = (&self.assessments, &self.controller);
        let held = |display: &DisplayId| {
            quiet
                || assessments.iter().any(|a| {
                    a.display == *display
                        && a.pending == Some(Correction::Off)
                        && controller.issued(display) == Some(Correction::On)
                })
        };
        let restored = self.corrector.verify_and_restore(held);
        if restored > 0 {
            tracing::info!(restored, "re-applied gamma ramps something else overwrote");
        }
        restored > 0
    }

    /// Something happened that Windows may follow with a ramp reset: check the displays closely for
    /// a moment (see [`super::watch`]).
    pub(super) fn watch_closely(&mut self) {
        let wait = self.watch.start(Instant::now());
        self.set_timer(TIMER_WATCH, wait);
    }

    /// A monitor's stored settings changed: its SDR white level may be new, and a ramp reset may
    /// follow. Check the displays closely for a moment.
    pub(super) fn monitor_settings_changed(&mut self) {
        let wait = self.watch.follow(Instant::now());
        self.set_timer(TIMER_WATCH, wait);
    }

    /// A close check: a new SDR white level is followed, and a correction something replaced is put
    /// back.
    pub(super) fn close_check(&mut self) {
        self.kill_timer(TIMER_WATCH);
        // While display events settle the displays are left alone, as on the heartbeat. The settled
        // refresh starts the watch again.
        if self.settle.pending() {
            self.watch.stop();
            return;
        }
        match active_displays() {
            Ok(fresh) if fresh == self.displays => {}
            // A display's white level is read after its HDR state, and a read that fails gives the
            // default level: one reading alone can show a slider move that never was, on a display
            // that is switching modes. Two that agree are followed; if they do not, the next check
            // sees what is changing.
            Ok(fresh) if white_levels_apart(&self.displays, &fresh) => {
                if active_displays().is_ok_and(|again| again == fresh) {
                    self.follow_white_levels(fresh);
                }
            }
            // More than a brightness changed, and Windows has yet to say so (a notice can outrun
            // its message): a display may be mid-switch. Only a correction on a display that has
            // left HDR cannot wait. The rest is for the display event on its way, or failing that
            // the heartbeat.
            Ok(_) => {
                self.release_displays_leaving_hdr();
                self.watch.stop();
                return;
            }
            Err(e) => tracing::debug!("enumerating displays: {e}"),
        }
        let restored = self.restore_ramps();
        let wait = self.watch.checked(Instant::now(), restored);
        self.set_timer(TIMER_WATCH, wait);
    }

    /// Starts timer `id` to fire after `wait`, if there is one.
    fn set_timer(&self, id: usize, wait: Option<Duration>) {
        if let Some(wait) = wait {
            let wait = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
            // SAFETY: our window.
            unsafe { SetTimer(Some(self.hwnd), id, wait, None) };
        }
    }

    /// The service has been gone for [`outage::GRACE`]: hand the displays back to Windows (see
    /// [`outage`]).
    pub(super) fn release_for_outage(&mut self) {
        if self.corrector.owes_identity() {
            tracing::warn!(
                "service unavailable for {}s; restoring default gamma until it is back",
                outage::GRACE.as_secs()
            );
        }
        // Every display that may hold a ramp of ours, including one whose last write failed (no
        // longer guarded, but possibly still showing the earlier correction), and a correction an
        // earlier run left on a managed display: without the service from the start, nothing else
        // would ever take that one off. Failed restores stay releasing, so the heartbeat keeps
        // retrying them.
        let managed = self.displays.iter().filter(|d| self.managed.contains(&d.id));
        for (id, e) in self.corrector.release_all_and_leftovers(managed) {
            tracing::warn!(display = %id, "restoring identity: {e}");
        }
        // Once the service is back, every display is decided afresh. A decision from before would be
        // written straight away, and its owner may have changed meanwhile, to a native HDR game say.
        self.controller.forget_decisions();
    }

    /// Clears a correction an earlier run left on a managed display, for a paused start: paused
    /// means untouched by us, and a ramp another program loaded is not ours to clear.
    pub(super) fn release_leftovers(&mut self) {
        for id in &self.managed {
            if let Some(screen) = self.displays.iter().find(|d| d.id == *id)
                && let Err(e) = self.corrector.release_if_ours(screen)
            {
                tracing::warn!(display = screen.friendly_name, "clearing a leftover correction: {e}");
            }
        }
    }

    /// Puts identity on every managed display, guarded or not.
    pub(super) fn release_managed(&mut self) {
        for id in &self.managed {
            if let Some(screen) = self.displays.iter().find(|d| d.id == *id)
                && let Err(e) = self.corrector.release(screen)
            {
                tracing::warn!(display = screen.friendly_name, "restoring identity: {e}");
            }
        }
    }
}

/// Whether a window with a client area of `client` (width and height in pixels) covers a display of
/// `screen`'s size: fullscreen, borderless or exclusive. A maximized window does not: its title bar
/// and the taskbar take some of the display.
fn covers(client: (u32, u32), screen: Rect) -> bool {
    screen.width() > 0
        && screen.height() > 0
        && i64::from(client.0) >= i64::from(screen.width())
        && i64::from(client.1) >= i64::from(screen.height())
}

/// Whether `fresh` is `known` but for SDR white levels (or no different at all): the same displays
/// in the same places and modes.
fn white_levels_apart(known: &[Display], fresh: &[Display]) -> bool {
    known.len() == fresh.len()
        && known
            .iter()
            .zip(fresh)
            .all(|(a, b)| Display { sdr_white_nits: b.sdr_white_nits, ..a.clone() } == *b)
}

/// The managed displays that `fresh` shows out of HDR.
fn left_hdr<'a>(managed: &[DisplayId], fresh: &'a [Display]) -> impl Iterator<Item = &'a Display> {
    fresh.iter().filter(|display| !display.hdr && managed.contains(&display.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(name: &str, hdr: bool) -> Display {
        Display {
            id: DisplayId(format!(r"\\?\DISPLAY#{name}")),
            gdi_name: format!(r"\\.\{name}"),
            friendly_name: name.to_owned(),
            hmonitor: 1,
            rect: Rect::default(),
            hdr,
            sdr_white_nits: 203.0,
        }
    }

    #[test]
    fn only_a_window_as_large_as_the_display_covers_it() {
        let screen = Rect { left: 3440, top: 0, right: 6880, bottom: 1440 };
        assert!(covers((3440, 1440), screen), "fullscreen");
        assert!(covers((3840, 2160), screen), "a game rendering larger than the display");
        assert!(!covers((3440, 1392), screen), "maximized: the taskbar and title bar are not its own");
        assert!(!covers((1720, 1440), screen), "snapped to half the display");
        assert!(!covers((3440, 1440), Rect::default()), "a display not placed yet");
    }

    #[test]
    fn a_new_white_level_is_told_from_any_other_display_change() {
        let known = [display("A", true), display("B", false)];
        assert!(white_levels_apart(&known, &known));
        let brighter = [Display { sdr_white_nits: 320.0, ..known[0].clone() }, known[1].clone()];
        assert!(white_levels_apart(&known, &brighter));
        let hdr_off = [Display { hdr: false, ..known[0].clone() }, known[1].clone()];
        assert!(!white_levels_apart(&known, &hdr_off));
        assert!(!white_levels_apart(&known, &known[..1]), "a display gone");
        assert!(!white_levels_apart(&known, &[known[1].clone(), known[0].clone()]), "another order");
    }

    #[test]
    fn only_managed_displays_that_left_hdr_are_released() {
        let fresh = [display("A", false), display("B", true), display("C", false)];
        let managed = [fresh[0].id.clone(), fresh[1].id.clone()];
        let left: Vec<&str> = left_hdr(&managed, &fresh).map(|d| d.friendly_name.as_str()).collect();
        assert_eq!(left, ["A"], "C was never managed, B is still HDR");
    }
}
