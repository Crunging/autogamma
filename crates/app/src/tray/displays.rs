//! Deciding and applying: what each managed display shows, and the gamma ramp it gets.

use std::time::Instant;

use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use super::settle::{self, DisplayEvent};
use super::{App, TIMER_DEADLINE, TIMER_DISPLAYS, outage};
use crate::controller::Assessment;
use crate::desktop::foreground_window;
use crate::live::LiveEnvironment;

impl App {
    pub(super) fn evaluate(&mut self) {
        let now = autogamma_etw::now();
        let replica = self.shared.replica();
        if !replica.synced() {
            drop(replica);
            if self.outage.should_release(Instant::now(), outage::GRACE) {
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
        match self.corrector.apply(screen, correction) {
            Ok(()) => tracing::info!(
                display = screen.friendly_name,
                app = stable.exe.as_deref().unwrap_or("-"),
                mode = %stable.mode,
                %correction,
                reason = stable.decision.reason.label(),
                "applied",
            ),
            Err(e) => {
                tracing::warn!(display = screen.friendly_name, "applying {correction}: {e}");
                self.controller.reissue(&a.display);
            }
        }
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

    /// Notes the foreground window. Switching windows explains the gamma resets so far: a game
    /// that takes exclusive fullscreen or changes the display mode resets the ramp as it comes and
    /// goes, and those resets must not leave the display to it as if it were competing for it.
    pub(super) fn note_foreground(&mut self) {
        let foreground = foreground_window();
        if foreground != self.foreground {
            self.foreground = foreground;
            self.corrector.forgive_overwrites();
        }
    }

    /// The displays have settled after a display event: re-read them, after a wake, unlock or
    /// display power-on write every correction again, and after a display change or a resume try
    /// it again on displays left to another program. Whatever reset a correction meanwhile came
    /// with the event, so it does not count toward leaving a display to another program, and a
    /// display that ignored writes meanwhile may take them now, so retries start over.
    pub(super) fn settle_displays(&mut self) {
        let settled = self.settle.settled();
        self.corrector.forgive_overwrites();
        self.corrector.restart_retries();
        self.refresh_displays(false);
        if settled.reassert {
            let shown = self.corrector.reassert();
            tracing::info!(shown, "re-applied gamma ramps after the displays woke");
        }
        if settled.retry_yielded {
            self.corrector.retry_yielded();
        }
    }

    /// Re-reads the displays and, if they changed (or `force`, after a settings change), recomputes which
    /// ones are managed.
    pub(super) fn refresh_displays(&mut self, force: bool) {
        let fresh = match active_displays() {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::warn!("enumerating displays: {e}");
                return;
            }
        };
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

    /// The service has been gone for [`outage::GRACE`]: hand the displays back to Windows (see
    /// [`outage`]).
    pub(super) fn release_for_outage(&mut self) {
        // Every display that may hold a ramp of ours, including one whose last write failed (no
        // longer guarded, but possibly still showing the earlier correction). Failed restores stay
        // releasing, so the heartbeat keeps retrying them.
        if self.corrector.owes_identity() {
            tracing::warn!(
                "service unavailable for {}s; restoring default gamma until it is back",
                outage::GRACE.as_secs()
            );
            for (id, e) in self.corrector.release_all() {
                tracing::warn!(display = %id, "restoring identity: {e}");
            }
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

/// The managed displays that `fresh` shows out of HDR.
fn left_hdr<'a>(managed: &[DisplayId], fresh: &'a [Display]) -> impl Iterator<Item = &'a Display> {
    fresh.iter().filter(|display| !display.hdr && managed.contains(&display.id))
}

#[cfg(test)]
mod tests {
    use autogamma_display::{GpuVendor, Rect};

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
            gpu: GpuVendor::Nvidia,
        }
    }

    #[test]
    fn only_managed_displays_that_left_hdr_are_released() {
        let fresh = [display("A", false), display("B", true), display("C", false)];
        let managed = [fresh[0].id.clone(), fresh[1].id.clone()];
        let left: Vec<&str> = left_hdr(&managed, &fresh).map(|d| d.friendly_name.as_str()).collect();
        assert_eq!(left, ["A"], "C was never managed, B is still HDR");
    }
}
