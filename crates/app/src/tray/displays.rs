//! Deciding and applying: what each managed display shows, and the gamma ramp it gets.

use std::time::{Duration, Instant};

use autogamma_core::policy::Correction;
use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use super::settle::{self, DisplayEvent};
use super::{App, TIMER_DEADLINE, TIMER_DISPLAYS, TIMER_FADE, TIMER_WATCH, outage};
use crate::controller::Assessment;
use crate::corrector::FADE_STEP;
use crate::live::LiveEnvironment;

impl App {
    pub(super) fn evaluate(&mut self) {
        let now = autogamma_etw::now();
        let replica = self.shared.replica();
        if !replica.synced() {
            drop(replica);
            if self.outage.should_release(Instant::now()) {
                self.release_for_outage();
            } else {
                self.stand_by_decisions();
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
        self.desktop.follow_replica(&replica);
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
            for a in &assessments {
                self.lean(a);
            }
        }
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
        // Faded there, from wherever the display is. Most often it is there already, or on its
        // way: it started when the verdict behind this decision first showed (see `lean`).
        match self.corrector.fade_to(screen, correction, Instant::now()) {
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

    /// Starts a display's correction on its way before its decision is made. While a verdict that
    /// would change the decision waits out its hold, the correction fades toward what it becomes if
    /// the verdict holds, and fades back from wherever it got to if the verdict does not. When it
    /// may start is the controller's call ([`Assessment::early`]).
    ///
    /// The holds still make every decision, when they always did. Most of them no longer delay
    /// what shows: a correction that used to jump a quarter or half a second after the change in
    /// front of it now moves with that change.
    ///
    /// This is also what asks again for a correction whose write failed, on its way or at the end
    /// of a fade: the corrector no longer counts that one as asked for.
    fn lean(&mut self, a: &Assessment<DisplayId>) {
        let Some(issued) = self.controller.issued(&a.display) else { return };
        self.head_for(&a.display, a.early.unwrap_or(issued));
    }

    /// The service is not answering, so nothing is known of what is in front: a correction that had
    /// started toward a decision not yet made goes back to the last one that was. A display handed
    /// back (paused, or the service gone too long) is asked for nothing and stays as it is.
    fn stand_by_decisions(&mut self) {
        for id in self.managed.clone() {
            if let Some(issued) = self.controller.issued(&id)
                && self.corrector.asked(&id).is_some_and(|asked| asked != issued)
            {
                self.head_for(&id, issued);
            }
        }
    }

    /// Sends `display`'s correction on its way to `want`, unless that is what it was last asked for.
    fn head_for(&mut self, display: &DisplayId, want: Correction) {
        if self.corrector.asked(display) == Some(want) {
            return;
        }
        let Some(screen) = self.displays.iter().find(|d| d.id == *display) else { return };
        match self.corrector.fade_to(screen, want, Instant::now()) {
            Ok(fading) => {
                tracing::debug!(display = screen.friendly_name, toward = %want, "heading");
                if fading {
                    self.set_timer(TIMER_FADE, Some(FADE_STEP));
                }
            }
            Err(e) => tracing::warn!(display = screen.friendly_name, "applying {want}: {e}"),
        }
    }

    /// The next step of every correction that is fading on or off.
    pub(super) fn fade_step(&mut self) {
        self.kill_timer(TIMER_FADE);
        let (failed, wait) = self.corrector.step(Instant::now());
        // Asked for again at the next evaluation (see `lean`). The decision stands, so it is not
        // issued again: that would log a decision nobody made.
        for (id, e) in failed {
            tracing::warn!(display = %id, "finishing a fade: {e}");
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
        match active_displays() {
            Ok(fresh) => self.release_left_hdr(&fresh),
            Err(e) => tracing::debug!("enumerating displays: {e}"),
        }
    }

    /// [`Self::release_displays_leaving_hdr`] by the displays as just read.
    fn release_left_hdr(&mut self, fresh: &[Display]) {
        let left: Vec<&Display> = left_hdr(&self.managed, fresh).collect();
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
    /// ones are managed. A recount `force` asks for waits for a read that succeeds (see [`Recount`]).
    pub(super) fn refresh_displays(&mut self, force: bool) {
        let fresh = active_displays().inspect_err(|e| tracing::warn!("enumerating displays: {e}")).ok();
        if let Some(fresh) = self.recount.scanned(&self.displays, fresh, force) {
            self.adopt_displays(fresh);
        }
    }

    /// Switches to the displays as just read, and recomputes which ones are managed.
    fn adopt_displays(&mut self, fresh: Vec<Display>) {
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
            // By what the display was last asked for, not by what it shows: a correction still
            // being retried there is retried for the new level, one fading on fades to it, and one
            // fading off ahead of its decision is left to go.
            if !self.config.paused
                && self.corrector.asked(&known.id) == Some(Correction::On)
                && let Err(e) = self.corrector.follow_white_level(known)
            {
                // Asked for again at the next evaluation (see `lean`), with no decision issued again.
                tracing::warn!(display = known.friendly_name, "applying {}: {e}", Correction::On);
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

    /// Something happened that Windows may follow with a ramp reset: check the ramps closely for a
    /// moment (see [`super::watch`]).
    pub(super) fn watch_closely(&mut self) {
        let wait = self.watch.start(Instant::now());
        self.set_timer(TIMER_WATCH, wait);
    }

    /// A monitor's stored settings changed: its SDR white level may be new, and a ramp reset may
    /// follow. Check the displays and the ramps closely for a moment.
    pub(super) fn monitor_settings_changed(&mut self) {
        let wait = self.watch.follow(Instant::now());
        self.set_timer(TIMER_WATCH, wait);
    }

    /// A close check: a correction something replaced is put back, and after a monitor's settings
    /// changed, a new SDR white level is followed (see [`super::watch`]).
    pub(super) fn close_check(&mut self) {
        self.kill_timer(TIMER_WATCH);
        // While display events settle the displays are left alone, as on the heartbeat. The settled
        // refresh starts the watch again.
        if self.settle.pending() {
            self.watch.stop();
            return;
        }
        if self.watch.scans(Instant::now()) && !self.scan_closely() {
            return;
        }
        let restored = self.restore_ramps();
        let wait = self.watch.checked(Instant::now(), restored);
        self.set_timer(TIMER_WATCH, wait);
    }

    /// Reads the displays for a close check after a monitor's settings changed, and follows a new SDR
    /// white level. False when more than a white level changed: the watch is over, and the display
    /// event on its way takes over.
    fn scan_closely(&mut self) -> bool {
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
            Ok(fresh) => {
                self.release_left_hdr(&fresh);
                self.watch.stop();
                return false;
            }
            Err(e) => tracing::debug!("enumerating displays: {e}"),
        }
        true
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

/// Whether which displays are managed has to be worked out again whatever the next display scan finds.
/// A settings change asks for it (an exclusion added or removed), and it stays owed until a scan
/// succeeds: a scan that fails is no reason to keep correcting a display just excluded, or to leave
/// one no longer excluded alone, and the scans after it find the same displays as before.
#[derive(Debug, Default)]
pub(super) struct Recount {
    owed: bool,
}

impl Recount {
    /// The displays to switch to after a scan that found `fresh` (`None`: it failed) where `known`
    /// were: `Some` if they changed or a recount is owed. `force` owes one.
    fn scanned(
        &mut self,
        known: &[Display],
        fresh: Option<Vec<Display>>,
        force: bool,
    ) -> Option<Vec<Display>> {
        self.owed |= force;
        let fresh = fresh?;
        (std::mem::take(&mut self.owed) || fresh != known).then_some(fresh)
    }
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
    use autogamma_display::Rect;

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
    fn a_settings_change_is_recounted_by_the_first_scan_that_succeeds() {
        // An exclusion is added, and the scan it asks for fails. The displays have not changed, so
        // only what is owed can make a later scan recount.
        let known = vec![display("A", true)];
        let mut recount = Recount::default();
        assert_eq!(recount.scanned(&known, None, true), None, "the scan the settings change asked for");
        assert_eq!(recount.scanned(&known, None, false), None, "and another that fails");
        assert_eq!(recount.scanned(&known, Some(known.clone()), false), Some(known.clone()));
        for _ in 0..3 {
            assert_eq!(recount.scanned(&known, Some(known.clone()), false), None, "once");
        }
        // A forced scan that succeeds recounts there and then, and any change is recounted anyway.
        assert_eq!(recount.scanned(&known, Some(known.clone()), true), Some(known.clone()));
        assert_eq!(recount.scanned(&known, Some(known.clone()), false), None);
        let hdr_off = vec![display("A", false)];
        assert_eq!(recount.scanned(&known, Some(hdr_off.clone()), false), Some(hdr_off));
    }

    #[test]
    fn only_managed_displays_that_left_hdr_are_released() {
        let fresh = [display("A", false), display("B", true), display("C", false)];
        let managed = [fresh[0].id.clone(), fresh[1].id.clone()];
        let left: Vec<&str> = left_hdr(&managed, &fresh).map(|d| d.friendly_name.as_str()).collect();
        assert_eq!(left, ["A"], "C was never managed, B is still HDR");
    }
}
