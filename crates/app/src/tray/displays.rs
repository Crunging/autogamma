//! Deciding and applying: what each managed display shows, and the gamma ramp it gets.

use std::time::{Duration, Instant};

use autogamma_core::policy::Correction;
use autogamma_display::{Display, DisplayId, EnumerateError, active_displays};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use super::settle::{self, DisplayEvent};
use super::{App, TIMER_DEADLINE, TIMER_DISPLAYS, TIMER_FADE, TIMER_WATCH, outage};
use crate::controller::Assessment;
use crate::corrector::FADE_STEP;
use crate::live::LiveEnvironment;
use crate::logging::news;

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
                // Nothing is put on a display the last scan did not confirm: `lean` asks again.
                if self.corrector.asked(&a.display) == Some(correction) {
                    tracing::info!(
                        display = screen.friendly_name,
                        app = stable.exe.as_deref().unwrap_or("-"),
                        mode = %stable.mode,
                        %correction,
                        reason = stable.decision.reason.label(),
                        "applied",
                    );
                }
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
        // No step is due while every fade left waits for a scan (see `App::scan`).
        if !self.corrector.is_fading() {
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
        match self.scan() {
            Ok((read, _)) => self.release_left_hdr(&read),
            Err(e) => tracing::debug!("enumerating displays: {e}"),
        }
    }

    /// Reads the displays: those read in full, and whether that is all of them. Until a scan shows a
    /// known display as it is known, no correction is put on it (see
    /// [`Corrector::set_unconfirmed`](crate::corrector::Corrector::set_unconfirmed)), and a fade
    /// there waits: one a scan lets go of carries on.
    fn scan(&mut self) -> Result<(Vec<Display>, bool), EnumerateError> {
        let scanned = active_displays(&self.displays);
        let read = scanned.as_ref().map_or(&[][..], |(read, _)| read.as_slice());
        self.corrector.set_unconfirmed(unconfirmed(&self.displays, read));
        if self.corrector.is_fading() {
            self.set_timer(TIMER_FADE, Some(FADE_STEP));
        }
        scanned
    }

    /// [`Self::scan`], with a display that could not be read in full taken to be as it was (see
    /// [`Self::refresh_displays`]). `None` if the displays could not be read at all.
    fn scan_as_known(&mut self) -> Option<Vec<Display>> {
        match self.scan() {
            Ok((read, true)) => Some(read),
            Ok((read, false)) => Some(carry_over(&self.displays, &read, &[])),
            Err(e) => {
                tracing::debug!("enumerating displays: {e}");
                None
            }
        }
    }

    /// [`Self::release_displays_leaving_hdr`] by the displays as just read in full.
    fn release_left_hdr(&mut self, fresh: &[Display]) {
        let left: Vec<&Display> = left_hdr(&self.managed, fresh).collect();
        if left.is_empty() {
            return;
        }
        for screen in left {
            tracing::info!(
                display = screen.friendly_name,
                "HDR turned off there or on a clone; restoring identity"
            );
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
        let since = self.settle.since();
        let reassert = self.settle.settled();
        self.corrector.restart_retries();
        if self.refresh_displays(false)
            && let Some(since) = since
        {
            self.watch.settled(since);
        }
        if reassert {
            let shown = self.corrector.reassert(self.held());
            tracing::info!(shown, "re-applied gamma ramps after the displays woke");
        }
    }

    /// Re-reads the displays and, if they changed (or `force`, after a settings change), recomputes which
    /// ones are managed. A recount `force` asks for waits for a read that succeeds (see `App::recount`).
    /// Returns whether every display was read in full.
    ///
    /// A display that could not be read in full is taken to be as it was, for one refresh or while
    /// display events are on their way (see [`carry_over`]): it is neither forgotten nor taken for
    /// another display, and the next refresh reads it again. No correction is put on it meanwhile.
    pub(super) fn refresh_displays(&mut self, force: bool) -> bool {
        self.recount |= force;
        let scanned = self.scan();
        if news(&mut self.display_error, scan_error(&scanned)) {
            if let Some(e) = &self.display_error {
                tracing::warn!("enumerating displays: {e}");
            } else {
                tracing::info!("enumerating displays works again");
            }
        }
        let Ok((read, complete)) = scanned else {
            return false;
        };
        let carried = if self.settle.pending() { &[][..] } else { &self.carried };
        let fresh = if complete { read.clone() } else { carry_over(&self.displays, &read, carried) };
        self.carried = unconfirmed(&fresh, &read);
        self.corrector.set_unconfirmed(self.carried.clone());
        if std::mem::take(&mut self.recount) || fresh != self.displays {
            self.adopt_displays(fresh);
        }
        complete
    }

    /// Follows the displays to where they are now, deciding nothing again: for leaving. One that
    /// cannot be read is taken to be where it was, as in [`Self::refresh_displays`].
    pub(super) fn follow_displays(&mut self) {
        if let Some(fresh) = self.scan_as_known() {
            self.corrector.update_displays(&fresh);
            self.managed = self.config.managed_ids(&fresh);
            self.displays = fresh;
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
        // Nothing is decided for a display found while paused, or while the service is gone, and it
        // may show a correction an earlier run left there.
        if self.config.paused || self.outage.released() {
            self.release_leftovers();
        }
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

    /// Puts back every correction something else replaced, except where [`Self::held`]. Returns
    /// whether there was one. A correction that would not come off is retried all the same.
    pub(super) fn restore_ramps(&mut self) -> bool {
        let restored = self.corrector.verify_and_restore(self.held());
        if restored > 0 {
            tracing::info!(restored, "re-applied gamma ramps something else overwrote");
        }
        restored > 0
    }

    /// The displays whose correction is not put back for now, if something replaced it.
    ///
    /// Not on a display whose correction is on and about to come off: a native HDR game coming to
    /// the front is also when Windows resets the ramp, and the correction put back would darken the
    /// game until its verdict has held long enough to take it off again. And on no display while
    /// display events settle (see [`super::settle`]), or just after a monitor's settings changed
    /// (see [`super::watch`]).
    fn held(&self) -> impl Fn(&DisplayId) -> bool + use<> {
        let quiet = self.settle.pending() || !self.watch.may_restore(Instant::now());
        let held: Vec<DisplayId> = self
            .assessments
            .iter()
            .filter(|a| {
                a.pending == Some(Correction::Off)
                    && self.controller.issued(&a.display) == Some(Correction::On)
            })
            .map(|a| a.display.clone())
            .collect();
        move |display| quiet || held.contains(display)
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
        match self.scan_as_known() {
            Some(fresh) if fresh == self.displays => {}
            // A display's white level is read after its HDR state: one reading alone can show a
            // slider move that never was, on a display that is switching modes. Two that agree are
            // followed; if they do not, the next check sees what is changing.
            Some(fresh) if white_levels_apart(&self.displays, &fresh) => {
                if self.scan_as_known().is_some_and(|again| again == fresh) {
                    self.follow_white_levels(fresh);
                }
            }
            // More than a brightness changed, and Windows has yet to say so (a notice can outrun
            // its message): a display may be mid-switch. Only a correction on a display that has
            // left HDR cannot wait. The rest is for the display event on its way, or failing that
            // the heartbeat.
            Some(fresh) => {
                self.release_left_hdr(&fresh);
                self.watch.stop();
                return false;
            }
            None => {}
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

    /// Clears a correction an earlier run left on a managed display, for a paused start and a display
    /// found while nothing decides for it: paused means untouched by us, and a ramp another program
    /// loaded is not ours to clear.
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

/// Whether `fresh` is `known` but for SDR white levels (or no different at all): the same displays
/// in the same places and modes.
fn white_levels_apart(known: &[Display], fresh: &[Display]) -> bool {
    known.len() == fresh.len()
        && known
            .iter()
            .zip(fresh)
            .all(|(a, b)| Display { sdr_white_nits: b.sdr_white_nits, ..a.clone() } == *b)
}

/// Why a display scan did not read every display, if it did not: logged once (see [`news`]). No
/// correction is put on a display that was read before and cannot be read now, until it can be.
pub(super) fn scan_error(scanned: &Result<(Vec<Display>, bool), EnumerateError>) -> Option<String> {
    match scanned {
        Ok((_, true)) => None,
        Ok((_, false)) => Some("some displays could not be read in full".to_owned()),
        Err(e) => Some(e.to_string()),
    }
}

/// The displays of `known` that `read` does not show as they are known: with the same identity at
/// the same GDI name.
fn unconfirmed(known: &[Display], read: &[Display]) -> Vec<DisplayId> {
    known
        .iter()
        .filter(|known| !read.iter().any(|read| read.id == known.id && read.gdi_name == known.gdi_name))
        .map(|known| known.id.clone())
        .collect()
}

/// The displays as `read` by a scan that could not read every display: each of `known` as read, or
/// where it was not, as known, unless a display read has its GDI name now. Displays first read are
/// last. So with nothing else changed, the displays are as known.
///
/// Nor is one kept again that was kept so before (`carried`): its monitor may never be read again,
/// swapped for one whose name cannot be read, say, and it would stand in for that one for good.
/// Let go, the monitor there goes by its GDI name from the next scan on, as at startup (see
/// [`active_displays`]).
fn carry_over(known: &[Display], read: &[Display], carried: &[DisplayId]) -> Vec<Display> {
    let as_read = known.iter().filter_map(|known| match read.iter().find(|read| read.id == known.id) {
        Some(read) => Some(read),
        None => (!carried.contains(&known.id) && !read.iter().any(|read| read.gdi_name == known.gdi_name))
            .then_some(known),
    });
    let first_read = read.iter().filter(|read| !known.iter().any(|known| known.id == read.id));
    as_read.chain(first_read).cloned().collect()
}

/// The managed displays that `fresh` shows out of HDR, or cloned to a display out of HDR: a clone
/// shares the ramp.
fn left_hdr<'a>(managed: &[DisplayId], fresh: &'a [Display]) -> impl Iterator<Item = &'a Display> {
    fresh.iter().filter(|display| {
        managed.contains(&display.id)
            && fresh.iter().any(|other| other.gdi_name == display.gdi_name && !other.hdr)
    })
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
    fn displays_that_cannot_be_read_are_logged_when_that_starts_and_ends() {
        let mut last = None;
        let reads = [None, Some("a"), Some("a"), Some("b"), None, None, Some("a")];
        let logged: Vec<bool> = reads.into_iter().map(|read| news(&mut last, read)).collect();
        assert_eq!(logged, [false, true, false, true, true, false, true]);
    }

    #[test]
    fn a_scan_that_cannot_read_every_display_is_logged_when_that_starts_and_ends() {
        let mut last = None;
        let scans = [true, false, false, true].map(|complete| Ok((Vec::new(), complete)));
        let logged: Vec<bool> = scans.iter().map(|scan| news(&mut last, scan_error(scan))).collect();
        assert_eq!(logged, [false, true, false, true]);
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
    fn a_display_that_could_not_be_read_is_kept_as_it_was_and_unconfirmed_until_it_is() {
        // Display A could not be read; B was read in full, out of HDR; C is as it was.
        let known = [display("A", true), display("B", true), display("C", true)];
        let read = [display("B", false), known[2].clone()];
        let fresh = carry_over(&known, &read, &[]);
        assert_eq!(fresh, [known[0].clone(), read[0].clone(), read[1].clone()], "A is kept, B is followed");
        assert_eq!(unconfirmed(&fresh, &read), [known[0].id.clone()], "no correction goes on A");
        let managed = [known[0].id.clone(), known[1].id.clone(), known[2].id.clone()];
        let left: Vec<&str> = left_hdr(&managed, &read).map(|d| d.friendly_name.as_str()).collect();
        assert_eq!(left, ["B"], "B is released, and A is not taken for a display out of HDR");

        // With nothing else changed, the displays are as they were.
        assert_eq!(carry_over(&known, &known[1..], &[]), known);
        // Read in full again: A is where it was.
        assert_eq!(unconfirmed(&fresh, &known), Vec::<DisplayId>::new());
    }

    #[test]
    fn a_gdi_name_that_passed_to_another_display_confirms_nothing() {
        // A dock: the display A was on is gone, and B has its GDI name.
        let known = [display("A", true), display("C", true)];
        let b = Display { gdi_name: known[0].gdi_name.clone(), ..display("B", false) };
        let read = [b, known[1].clone()];
        assert_eq!(unconfirmed(&known, &read), [known[0].id.clone()], "no step of A's goes to B");
        // Were another display not read in full, A would still not be kept at a name B is shown at.
        let fresh = carry_over(&known, &read, &[]);
        assert_eq!(fresh.iter().map(|d| d.friendly_name.as_str()).collect::<Vec<_>>(), ["C", "B"]);
        // A display renamed in full is followed, not held.
        let renamed =
            [Display { gdi_name: r"\\.\DISPLAY9".to_owned(), ..known[0].clone() }, known[1].clone()];
        assert_eq!(unconfirmed(&known, &renamed), [known[0].id.clone()]);
        assert_eq!(unconfirmed(&renamed, &renamed), Vec::<DisplayId>::new());
        // Nothing read at all confirms nothing.
        assert_eq!(unconfirmed(&known, &[]).len(), 2);
    }

    #[test]
    fn only_managed_displays_that_left_hdr_are_released() {
        let fresh = [display("A", false), display("B", true), display("C", false)];
        let managed = [fresh[0].id.clone(), fresh[1].id.clone()];
        let left: Vec<&str> = left_hdr(&managed, &fresh).map(|d| d.friendly_name.as_str()).collect();
        assert_eq!(left, ["A"], "C was never managed, B is still HDR");
        // A and its clone D were both HDR, and A is managed. D leaving HDR takes the ramp with it.
        let clone = Display { id: DisplayId(r"\\?\DISPLAY#D".to_owned()), ..display("B", false) };
        let fresh = [display("B", true), clone];
        let left: Vec<&str> = left_hdr(&managed, &fresh).map(|d| d.friendly_name.as_str()).collect();
        assert_eq!(left, ["B"]);
    }

    #[test]
    fn a_display_that_cannot_be_read_is_kept_by_one_refresh_and_not_for_good() {
        // A was read by its identity before, and the monitor at its GDI name cannot be read now:
        // swapped for one whose name lookup never works, say.
        let known = [display("A", true), display("B", true)];
        let read = [known[1].clone()];
        let fresh = carry_over(&known, &read, &[]);
        assert_eq!(fresh, known);
        let carried = unconfirmed(&fresh, &read);
        assert_eq!(carried, [known[0].id.clone()]);
        // Not read by the next refresh either, it is let go.
        let fresh = carry_over(&fresh, &read, &carried);
        assert_eq!(fresh, read, "the scan after lists the monitor there by its GDI name");
        assert_eq!(unconfirmed(&fresh, &read), Vec::<DisplayId>::new());
        // One read again is as read, wherever the last refresh had it.
        assert_eq!(carry_over(&known, &known, &carried), known);
    }
}
