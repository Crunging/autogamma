//! Turning per-display corrections into hardware gamma ramps.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use autogamma_core::policy::Correction;
use autogamma_display::{
    Display, DisplayId, GammaController, GammaRamp, GammaTarget, GdiRamps, RampDevice, RampError,
};

/// How long a correction takes to fade on or off a display: long enough to read as the picture
/// easing over and not as a jump, short enough to be over by the time an app that has just come to
/// the front is looked at.
pub const FADE: Duration = Duration::from_millis(400);

/// How long between the ramps a fade writes. A window timer does not fire much more often.
pub const FADE_STEP: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub struct Corrector<D = GdiRamps> {
    gamma: GammaController<D>,
    target: GammaTarget,
    fades: Vec<Fade>,
    /// What each display was last asked to show, whether or not it shows it yet. A display that
    /// was handed back, or never asked for anything, has no entry.
    asked: HashMap<DisplayId, Correction>,
    /// The displays the last scan did not show where they were known to be (the same identity at
    /// the same GDI name), or could not read: their GDI name may point at another display now (a
    /// dock or a KVM switch hands names on). No correction is put on one until a scan shows it
    /// again, and one on its way there waits where it is. Identity, which harms no display, is
    /// written at once.
    unconfirmed: Vec<DisplayId>,
}

/// A correction on its way on or off a display.
#[derive(Debug)]
struct Fade {
    /// The display as last heard of: its white level decides the ramp.
    display: Display,
    /// How much of the correction shows: none of it at 0, all of it at 1.
    level: f64,
    toward: Correction,
    /// When `level` was last moved on: `None` while the fade waits on an unconfirmed display, so
    /// that it goes on from where it stopped and not from where the time since would have taken it.
    moved: Option<Instant>,
    started: Instant,
    steps: u32,
}

impl Fade {
    /// Whether the fade is where it was heading, to within what adding up the steps can be off by.
    /// The ramp written on arrival is the exact one either way.
    fn arrived(&self) -> bool {
        const NEAR: f64 = 1e-6;
        match self.toward {
            Correction::On => self.level >= 1.0 - NEAR,
            Correction::Off => self.level <= NEAR,
        }
    }
}

impl Corrector {
    #[must_use]
    pub fn new(target: GammaTarget) -> Self {
        tracing::debug!(%target, "gamma corrector ready");
        Self {
            gamma: GammaController::new(),
            target,
            fades: Vec::new(),
            asked: HashMap::new(),
            unconfirmed: Vec::new(),
        }
    }
}

impl<D: RampDevice> Corrector<D> {
    /// Changes the target curve. The caller re-applies every display afterwards.
    pub fn set_target(&mut self, target: GammaTarget) {
        self.target = target;
    }

    /// Makes `display` show `correction` at once, ending any fade there.
    pub fn apply(&mut self, display: &Display, correction: Correction) -> Result<(), RampError> {
        self.fades.retain(|fade| fade.display.id != display.id);
        self.finish(display, correction)
    }

    /// Makes `display` show `correction` gradually over [`FADE`], if the display does not show it
    /// already: [`step`](Self::step) then carries it there, and this returns `true`.
    /// Otherwise this is [`apply`](Self::apply). A fade already running there carries on from
    /// where it is, turned round if need be.
    ///
    /// Off where a correction is still coming off writes nothing: the guard writes identity there
    /// at every check until it shows, and another write now would only fail again and say so.
    ///
    /// On an unconfirmed display (see [`set_unconfirmed`](Self::set_unconfirmed)), Off is put
    /// there at once, with no fade. On is not put there at all, nor counted as asked for: whoever
    /// asked asks again.
    pub fn fade_to(
        &mut self,
        display: &Display,
        correction: Correction,
        now: Instant,
    ) -> Result<bool, RampError> {
        if self.unconfirmed.contains(&display.id) {
            return match correction {
                Correction::Off => self.apply(display, correction).map(|()| false),
                Correction::On => Ok(false),
            };
        }
        if let Some(fade) = self.fades.iter_mut().find(|fade| fade.display.id == display.id) {
            fade.display = display.clone();
            fade.toward = correction;
            self.asked.insert(display.id.clone(), correction);
            return Ok(true);
        }
        if correction == Correction::Off && self.gamma.is_releasing(&display.id) {
            self.asked.insert(display.id.clone(), correction);
            return Ok(false);
        }
        let level = if self.shows_correction(display, correction) { 1.0 } else { 0.0 };
        let fade = Fade {
            display: display.clone(),
            level,
            toward: correction,
            moved: Some(now),
            started: now,
            steps: 0,
        };
        if fade.arrived() {
            return self.finish(display, correction).map(|()| false);
        }
        self.asked.insert(display.id.clone(), correction);
        self.fades.push(fade);
        Ok(true)
    }

    /// Whether `display` shows the correction right now, read from the display and not remembered.
    ///
    /// Windows resets the ramp under a game that takes the display: a correction faded off from
    /// what was last written would first be written back over the game. And an earlier run that
    /// was killed leaves its correction behind: that one is carried on from, not faded on again
    /// from nothing, and is this run's to keep or take off from then on, as if it had written it.
    ///
    /// A display that cannot be read cannot be watched for a reset either. It is taken to be where
    /// it is going (`toward`), so nothing is faded there and its correction is written at once, as
    /// it always was.
    fn shows_correction(&mut self, display: &Display, toward: Correction) -> bool {
        match self.gamma.holds(display) {
            Ok(Some(held)) => held,
            Ok(None) => {
                let whole = self.correction(display);
                let shows = self.gamma.shows(display, &whole);
                if shows {
                    self.gamma.adopt(display, &whole);
                }
                shows
            }
            Err(_) => toward == Correction::On,
        }
    }

    /// Carries every fade on to where it should be at `now`. Returns the displays whose fade could
    /// not be finished, each with why (as when [`apply`](Self::apply) fails), and how long until
    /// the next step: `None` once no fade is left.
    ///
    /// A fade whose step fails is not carried on through more failing writes: it is finished at
    /// once, and reported if that fails too.
    ///
    /// On an unconfirmed display (see [`set_unconfirmed`](Self::set_unconfirmed)), a correction on
    /// its way off is taken off at once, and one on its way on waits where it is, writing nothing,
    /// with no step due for it.
    pub fn step(&mut self, now: Instant) -> (Vec<(DisplayId, RampError)>, Option<Duration>) {
        let mut failed = Vec::new();
        for mut fade in std::mem::take(&mut self.fades) {
            let unconfirmed = self.unconfirmed.contains(&fade.display.id);
            if unconfirmed && fade.toward == Correction::On {
                fade.moved = None;
                self.fades.push(fade);
                continue;
            }
            let part = fade
                .moved
                .map_or(0.0, |moved| now.saturating_duration_since(moved).as_secs_f64() / FADE.as_secs_f64());
            fade.moved = Some(now);
            fade.steps += 1;
            fade.level = match fade.toward {
                Correction::On => (fade.level + part).min(1.0),
                Correction::Off => (fade.level - part).max(0.0),
            };
            if !unconfirmed && !fade.arrived() && self.carry_on(&fade) {
                self.fades.push(fade);
                continue;
            }
            tracing::debug!(
                display = %fade.display.id,
                toward = %fade.toward,
                steps = fade.steps,
                took = ?now.saturating_duration_since(fade.started),
                "fade finished"
            );
            if let Err(error) = self.finish(&fade.display, fade.toward) {
                failed.push((fade.display.id, error));
            }
        }
        let moving = self.fades.iter().any(|fade| !self.unconfirmed.contains(&fade.display.id));
        (failed, moving.then_some(FADE_STEP))
    }

    /// Writes the ramp for where `fade` stands. Returns whether the fade goes on from there.
    ///
    /// It does not once the write fails. Nor once something else has replaced the correction it is
    /// taking off, or the display can no longer be read to tell: Windows resets the ramp under a
    /// game that takes the display, nothing of ours is left there to take off, and another step
    /// would write it back over the game. Nor once it is so near its end that the step is the last
    /// ramp: that one is written whole and checked, not as a step.
    fn carry_on(&mut self, fade: &Fade) -> bool {
        if fade.toward == Correction::Off && !matches!(self.gamma.holds(&fade.display), Ok(Some(true) | None))
        {
            tracing::debug!(display = %fade.display.id, "the correction fading off was replaced");
            return false;
        }
        let whole = self.correction(&fade.display);
        let ramp = GammaRamp::IDENTITY.blend(&whole, ease(fade.level));
        let last = match fade.toward {
            Correction::On => ramp == whole,
            Correction::Off => ramp.is_identity(),
        };
        if last {
            return false;
        }
        if let Err(error) = self.gamma.pass(&fade.display, &ramp, &whole) {
            tracing::debug!(display = %fade.display.id, %error, "a fade step failed");
            return false;
        }
        true
    }

    /// `display`'s SDR white level changed while its correction is on: writes the correction for
    /// the new level. A fade running there takes the new level from its next step instead.
    pub fn follow_white_level(&mut self, display: &Display) -> Result<(), RampError> {
        if let Some(fade) = self.fades.iter_mut().find(|fade| fade.display.id == display.id) {
            fade.display = display.clone();
            return Ok(());
        }
        self.finish(display, Correction::On)
    }

    /// Re-asserts ramps something else overwrote (fullscreen games, driver resets, other tools),
    /// but not on a display `held` names, nor on an unconfirmed one (see
    /// [`set_unconfirmed`](Self::set_unconfirmed)). A correction that would not come off is
    /// retried on every display, held or not.
    ///
    /// Nor on a display that is fading: its next step writes it again within moments, and a
    /// correction on its way off must not be put back.
    pub fn verify_and_restore(&mut self, held: impl Fn(&DisplayId) -> bool) -> usize {
        let (fades, unconfirmed) = (&self.fades, &self.unconfirmed);
        let held = |id: &DisplayId| {
            held(id) || unconfirmed.contains(id) || fades.iter().any(|fade| fade.display.id == *id)
        };
        self.gamma.verify_and_restore_unless(Instant::now(), held)
    }

    /// Writes every correction again, for after a wake, an unlock or a display powering on, when
    /// a driver may have dropped a ramp without read-back showing it. On a display `held` names,
    /// an unconfirmed one, or one that is fading, it is written at the first check where it is
    /// none of these.
    pub fn reassert(&mut self, held: impl Fn(&DisplayId) -> bool) -> usize {
        let (fades, unconfirmed) = (&self.fades, &self.unconfirmed);
        let held = |id: &DisplayId| {
            held(id) || unconfirmed.contains(id) || fades.iter().any(|fade| fade.display.id == *id)
        };
        self.gamma.reassert(Instant::now(), held)
    }

    /// Names the displays the last scan did not show where they were known to be, in place of
    /// those named before: until a scan shows a display again, no correction is put on it.
    pub fn set_unconfirmed(&mut self, displays: Vec<DisplayId>) {
        self.unconfirmed = displays;
    }

    /// Starts the pacing of pending rewrites over, for once display events settle: a display
    /// that ignored writes may take them again.
    pub fn restart_retries(&mut self) {
        self.gamma.restart_retries();
    }

    /// Follows a topology change: forgets displays that are gone. A fade follows its display to
    /// the GDI name it has now, so that no step goes to whichever display has the old one.
    pub fn update_displays(&mut self, displays: &[Display]) {
        self.fades.retain_mut(|fade| {
            let current = displays.iter().find(|display| display.id == fade.display.id);
            current.is_some_and(|current| {
                fade.display = current.clone();
                true
            })
        });
        self.asked.retain(|id, _| displays.iter().any(|display| display.id == *id));
        self.gamma.update_displays(displays);
    }

    /// Puts identity back on `display` and stops guarding it (it stopped being managed).
    pub fn release(&mut self, display: &Display) -> Result<(), RampError> {
        self.forget(&display.id);
        self.gamma.set(display, None)
    }

    /// Puts identity back on `display` if it shows a correction this app makes, at any target or
    /// SDR white level (one a crashed run left behind, say), and leaves any other ramp alone.
    /// Returns whether it wrote identity.
    pub fn release_if_ours(&mut self, display: &Display) -> Result<bool, RampError> {
        self.forget(&display.id);
        self.gamma.release_if_ours(display)
    }

    /// Restores identity everywhere we wrote. Call on shutdown and pause.
    pub fn release_all(&mut self) -> Vec<(DisplayId, RampError)> {
        self.fades.clear();
        self.asked.clear();
        self.gamma.release_all()
    }

    /// Restores identity everywhere we wrote, as [`Self::release_all`] does, and on each of
    /// `displays` that shows a correction this app makes though this run did not write it (one a
    /// crashed run left behind), leaving any other ramp alone.
    pub fn release_all_and_leftovers<'a>(
        &mut self,
        displays: impl IntoIterator<Item = &'a Display>,
    ) -> Vec<(DisplayId, RampError)> {
        self.fades.clear();
        self.asked.clear();
        self.gamma.release_all_and_leftovers(displays)
    }

    /// [`release_all_and_leftovers`](Self::release_all_and_leftovers), tried up to `tries` times,
    /// `apart` apart, until every release has ended: for leaving, when nothing will retry them
    /// after. Returns the displays whose release has still not ended, each with why.
    pub fn release_for_good(
        &mut self,
        displays: &[Display],
        tries: u32,
        apart: Duration,
    ) -> Vec<(DisplayId, RampError)> {
        let mut failures = self.release_all_and_leftovers(displays);
        for _ in 1..tries {
            if failures.is_empty() {
                break;
            }
            std::thread::sleep(apart);
            failures = self.release_all_and_leftovers(displays);
        }
        failures
    }

    /// Whether any display may hold a ramp of ours, including one whose last write failed.
    #[must_use]
    pub fn owes_identity(&self) -> bool {
        self.gamma.owes_identity()
    }

    /// Whether a correction is on its way on or off somewhere, for [`step`](Self::step) to carry on.
    #[must_use]
    pub fn is_fading(&self) -> bool {
        !self.fades.is_empty()
    }

    /// What `id` was last asked to show, by [`apply`](Self::apply) or [`fade_to`](Self::fade_to),
    /// whether or not it shows it yet: a fade may be on its way there, or a write that did not
    /// show being retried. `None` once the display is handed back, and after a correction could
    /// not be written at all: whoever asked is told, and asks again.
    #[must_use]
    pub fn asked(&self, id: &DisplayId) -> Option<Correction> {
        self.asked.get(id).copied()
    }

    /// Whether `id` holds the correction (as far as the last write and read-back know), or is
    /// fading to it.
    #[must_use]
    pub fn is_correcting(&self, id: &DisplayId) -> bool {
        match self.fades.iter().find(|fade| fade.display.id == *id) {
            Some(fade) => fade.toward == Correction::On,
            None => self.gamma.applied(id).is_some(),
        }
    }

    /// Whether taking the correction off `id` failed and is being retried. Until it succeeds the
    /// display most likely still shows the correction.
    #[must_use]
    pub fn is_releasing(&self, id: &DisplayId) -> bool {
        self.gamma.is_releasing(id)
    }

    /// The whole correction for `display`.
    fn correction(&self, display: &Display) -> GammaRamp {
        GammaRamp::hdr_correction(self.target, display.sdr_white_nits)
    }

    /// Writes `correction` to `display`, whole and checked, as what it is asked to show.
    fn finish(&mut self, display: &Display, correction: Correction) -> Result<(), RampError> {
        let written = self.write(display, correction);
        // A correction that would not come off is the guard's to put right: it writes identity
        // again at every check. Asking again would only start another fade over that.
        if written.is_ok() || self.gamma.is_releasing(&display.id) {
            self.asked.insert(display.id.clone(), correction);
        } else {
            self.asked.remove(&display.id);
        }
        written
    }

    fn write(&mut self, display: &Display, correction: Correction) -> Result<(), RampError> {
        let ramp = (correction == Correction::On).then(|| self.correction(display));
        self.gamma.set(display, ramp.as_ref())
    }

    /// `id` is handed back: nothing is on its way there, and nothing is asked of it.
    fn forget(&mut self, id: &DisplayId) {
        self.fades.retain(|fade| fade.display.id != *id);
        self.asked.remove(id);
    }
}

/// Where a fade stands in what it shows, for where it stands in time: slow to start and to finish
/// (smoothstep), so neither end shows as a kink.
fn ease(level: f64) -> f64 {
    level * level * (3.0 - 2.0 * level)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use autogamma_display::Rect;

    use super::*;

    #[derive(Debug, Default)]
    struct State {
        shown: HashMap<String, GammaRamp>,
        /// Every ramp written, in order.
        written: Vec<GammaRamp>,
        reads: usize,
        reject_writes: bool,
        /// The next this many writes fail.
        failing_writes: usize,
        /// Writes go through and change nothing, as on a display that is still waking up.
        ignore_writes: bool,
        unreadable: bool,
    }

    /// Ramps held in memory. Never touches a real display.
    #[derive(Clone, Debug, Default)]
    struct Ramps(Rc<RefCell<State>>);

    impl RampDevice for Ramps {
        fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
            let mut state = self.0.borrow_mut();
            if state.unreadable {
                return Err(RampError::Read(gdi_name.to_owned()));
            }
            state.reads += 1;
            Ok(state.shown.get(gdi_name).cloned().unwrap_or(GammaRamp::IDENTITY))
        }

        fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
            let mut state = self.0.borrow_mut();
            if state.reject_writes || state.failing_writes > 0 {
                state.failing_writes = state.failing_writes.saturating_sub(1);
                return Err(RampError::Write(gdi_name.to_owned()));
            }
            state.written.push(ramp.clone());
            if !state.ignore_writes {
                state.shown.insert(gdi_name.to_owned(), ramp.clone());
            }
            Ok(())
        }
    }

    /// A corrector over one simulated display at 200 nits.
    struct Bench {
        corrector: Corrector<Ramps>,
        ramps: Ramps,
        screen: Display,
        t0: Instant,
    }

    fn bench() -> Bench {
        let ramps = Ramps::default();
        let corrector = Corrector {
            gamma: GammaController::with_device(ramps.clone()),
            target: GammaTarget::Gamma22,
            fades: Vec::new(),
            asked: HashMap::new(),
            unconfirmed: Vec::new(),
        };
        Bench { corrector, ramps, screen: display(200.0), t0: Instant::now() }
    }

    impl Bench {
        /// Puts `ramp` on the display from outside: as an earlier run left it, or as Windows
        /// resets it.
        fn leave(&self, ramp: GammaRamp) {
            self.ramps.0.borrow_mut().shown.insert(self.screen.gdi_name.clone(), ramp);
        }

        /// What the display shows now.
        fn shown(&self) -> GammaRamp {
            self.shown_on(&self.screen)
        }

        fn shown_on(&self, screen: &Display) -> GammaRamp {
            self.ramps.0.borrow().shown.get(&screen.gdi_name).cloned().unwrap_or(GammaRamp::IDENTITY)
        }

        /// How many ramps have been written so far.
        fn written(&self) -> usize {
            self.ramps.0.borrow().written.len()
        }

        /// Whether every ramp written after the first `earlier` was identity.
        fn only_identity_since(&self, earlier: usize) -> bool {
            self.ramps.0.borrow().written[earlier..].iter().all(GammaRamp::is_identity)
        }

        /// How far what shows is from no correction at all.
        fn depth(&self) -> u16 {
            self.shown().max_abs_diff(&GammaRamp::IDENTITY)
        }

        /// Steps the fades at `after` from the start. Returns whether they are all done, none failed.
        fn step(&mut self, after: Duration) -> bool {
            let (failed, wait) = self.corrector.step(self.t0 + after);
            assert!(failed.is_empty(), "{failed:?}");
            assert!(wait.is_none_or(|wait| wait == FADE_STEP));
            wait.is_none()
        }
    }

    fn display(white: f64) -> Display {
        Display {
            id: DisplayId(r"\\?\DISPLAY#TEST1".to_owned()),
            gdi_name: r"\\.\DISPLAY1".to_owned(),
            friendly_name: "Test".to_owned(),
            hmonitor: 1,
            rect: Rect::default(),
            hdr: true,
            sdr_white_nits: white,
        }
    }

    fn full(white: f64) -> GammaRamp {
        GammaRamp::hdr_correction(GammaTarget::Gamma22, white)
    }

    fn full_depth() -> u16 {
        full(200.0).max_abs_diff(&GammaRamp::IDENTITY)
    }

    #[test]
    fn a_correction_fades_on_over_the_fade_time_and_ends_exact() {
        let mut b = bench();
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.depth(), 0, "nothing shows before the first step");
        assert!(b.corrector.is_correcting(&b.screen.id), "it counts as on from the start");

        let mut before = 0;
        for tenth in 1..10 {
            assert!(!b.step(FADE / 10 * tenth));
            let now = b.depth();
            assert!(now > before, "step {tenth} shows more of the correction than the one before");
            assert!(now < full_depth());
            before = now;
        }
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn a_correction_fades_off_and_ends_on_identity_with_nothing_owed() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        assert!(b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        assert!(!b.corrector.is_correcting(&b.screen.id), "it counts as off from the start");
        assert!(!b.step(FADE / 2));
        assert!(b.depth() > 0 && b.depth() < full_depth());
        assert!(b.step(FADE));
        assert!(b.shown().is_identity());
        assert!(!b.corrector.owes_identity());
    }

    #[test]
    fn a_fade_turned_round_goes_back_from_where_it_is() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        b.step(FADE / 4);
        let a_quarter_gone = b.depth();
        assert!(a_quarter_gone < full_depth());

        // The reason to take it off did not hold.
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0 + FADE / 4).unwrap());
        assert!(!b.step(FADE * 3 / 8));
        assert!(b.depth() > a_quarter_gone, "on its way back, not started over from nothing");
        // A quarter of the way took a quarter of the time to undo.
        assert!(b.step(FADE / 2));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn asking_again_for_what_a_fade_is_heading_to_does_not_start_it_over() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        b.step(FADE / 2);
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0 + FADE * 3 / 4).unwrap());
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn what_a_display_already_shows_is_not_faded_to() {
        let mut b = bench();
        assert!(!b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        // Another target curve for a correction that is on is written at once.
        b.corrector.set_target(GammaTarget::Gamma24);
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.shown(), GammaRamp::hdr_correction(GammaTarget::Gamma24, 200.0));
    }

    #[test]
    fn a_correction_an_earlier_run_left_is_carried_on_from() {
        // Kept on: nothing is faded on again from nothing.
        let mut b = bench();
        b.leave(full(200.0));
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.shown(), full(200.0));
        assert!(b.corrector.is_correcting(&b.screen.id));

        // Taken off: faded off from all of it.
        let mut b = bench();
        b.leave(full(200.0));
        assert!(b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        assert_eq!(b.shown(), full(200.0), "nothing changes before the first step");
        assert!(!b.step(FADE / 2));
        assert!(b.depth() > 0 && b.depth() < full_depth());
        assert!(b.step(FADE));
        assert!(b.shown().is_identity());
        assert!(!b.corrector.owes_identity());
    }

    #[test]
    fn a_correction_an_earlier_run_left_and_windows_reset_before_the_first_step_stays_off() {
        let mut b = bench();
        b.leave(full(200.0));
        assert!(b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        // A game takes the display before the fade's first step.
        b.leave(GammaRamp::IDENTITY);
        let written = b.written();
        assert!(b.step(FADE / 4));
        assert!(b.only_identity_since(written), "nothing of it is written back");
        assert!(b.shown().is_identity());
    }

    #[test]
    fn a_correction_an_earlier_run_left_comes_off_at_exit_before_the_first_step() {
        let mut b = bench();
        b.leave(full(200.0));
        assert!(b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        assert!(b.corrector.release_all().is_empty());
        assert!(b.shown().is_identity());
    }

    #[test]
    fn a_correction_an_earlier_run_left_and_kept_on_is_not_written_again() {
        let mut b = bench();
        b.leave(full(200.0));
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.written(), 0);
        assert!(b.corrector.is_correcting(&b.screen.id));
        assert!(b.corrector.release_all().is_empty());
        assert!(b.shown().is_identity());
    }

    #[test]
    fn asking_again_for_a_correction_to_come_off_while_it_is_coming_off_writes_nothing() {
        // The display drops writes as the correction fades off: identity does not take, and the
        // guard writes it again at every check, for as long as it may take (a step so faint it
        // may be how the display shows identity is given ten seconds).
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.ramps.0.borrow_mut().ignore_writes = true;
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        let (failed, _) = b.corrector.step(b.t0 + FADE / 2);
        assert_eq!(failed.len(), 1);
        assert!(b.corrector.is_releasing(&b.screen.id));
        // The decision is handed out again meanwhile (a settings change, say).
        let written = b.written();
        for _ in 0..10 {
            assert!(!b.corrector.fade_to(&b.screen, Correction::Off, b.t0 + FADE).unwrap());
        }
        assert_eq!(b.written(), written);
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::Off));
        b.ramps.0.borrow_mut().ignore_writes = false;
        b.corrector.verify_and_restore(|_| false);
        assert!(b.shown().is_identity());
        assert!(!b.corrector.owes_identity());
    }

    #[test]
    fn a_fade_on_an_unconfirmed_display_waits_where_it_is_with_no_step_due() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        let a_quarter = b.depth();
        let written = b.written();
        // The display's GDI name may point at another display for now.
        b.corrector.set_unconfirmed(vec![b.screen.id.clone()]);
        let (failed, wait) = b.corrector.step(b.t0 + FADE / 2);
        assert_eq!((failed.len(), wait), (0, None), "no timer runs for it");
        assert!(b.corrector.is_fading());
        assert_eq!(b.written(), written, "nothing is written while it waits");
        // Confirmed long after, it carries on from a quarter of the way, not from where the time
        // would have taken it.
        b.corrector.set_unconfirmed(Vec::new());
        assert!(!b.step(FADE * 10));
        assert_eq!(b.depth(), a_quarter);
        assert!(!b.step(FADE * 10 + FADE / 4));
        assert!(b.depth() > a_quarter && b.depth() < full_depth());
        assert!(b.step(FADE * 10 + FADE * 3 / 4));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn on_an_unconfirmed_display_a_correction_comes_off_at_once_and_goes_on_once_it_is_confirmed() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.set_unconfirmed(vec![b.screen.id.clone()]);
        // Identity harms whichever display the GDI name points at now. A correction might.
        assert!(!b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        assert!(b.shown().is_identity(), "off with no fade");
        let written = b.written();
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.written(), written, "nothing is put on it");
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::Off), "so On is asked for again");

        b.corrector.set_unconfirmed(Vec::new());
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(200.0));

        // One on its way off comes off at the next step.
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0 + FADE).unwrap();
        assert!(!b.step(FADE * 5 / 4));
        b.corrector.set_unconfirmed(vec![b.screen.id.clone()]);
        assert!(b.step(FADE * 3 / 2));
        assert!(b.shown().is_identity());
    }

    #[test]
    fn a_correction_coming_off_a_display_just_unconfirmed_is_not_turned_round() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        b.corrector.set_unconfirmed(vec![b.screen.id.clone()]);
        // On again before the next step: what is part way off is not held there.
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0 + FADE / 4).unwrap());
        assert!(b.step(FADE / 2));
        assert!(b.shown().is_identity());
    }

    #[test]
    fn a_correction_is_not_put_back_on_an_unconfirmed_display() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.leave(GammaRamp::IDENTITY);
        b.corrector.set_unconfirmed(vec![b.screen.id.clone()]);
        assert_eq!(b.corrector.verify_and_restore(|_| false), 0);
        assert_eq!(b.corrector.reassert(|_| false), 0);
        assert!(b.shown().is_identity());
        b.corrector.set_unconfirmed(Vec::new());
        assert_eq!(b.corrector.verify_and_restore(|_| false), 1);
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn a_wake_rewrite_waits_for_a_fade() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        let written = b.written();
        assert_eq!(b.corrector.reassert(|_| false), 0);
        assert_eq!(b.written(), written, "its next step writes it again");
        assert!(b.step(FADE));
        assert!(b.shown().is_identity());
    }

    #[test]
    fn a_correction_a_wake_rewrite_still_owes_comes_off_at_once() {
        // After a wake the driver may have reset the ramp while it reads back ours, and the
        // rewrite is waiting for the display. Read-back cannot say what shows, so an HDR game
        // coming to the front gets identity at once, not a fade written over it.
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        assert_eq!(b.corrector.reassert(|_| true), 0);
        let written = b.written();
        assert!(!b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        assert!(b.only_identity_since(written));
        assert!(b.shown().is_identity());
    }

    #[test]
    fn leaving_retries_what_did_not_come_off() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.ramps.0.borrow_mut().failing_writes = 2;
        let screens = [b.screen.clone()];
        assert!(b.corrector.release_for_good(&screens, 3, Duration::ZERO).is_empty());
        assert!(b.shown().is_identity());

        // One an earlier run left too.
        let mut b = bench();
        b.leave(full(200.0));
        b.ramps.0.borrow_mut().failing_writes = 1;
        assert!(b.corrector.release_for_good(&screens, 2, Duration::ZERO).is_empty());
        assert!(b.shown().is_identity());

        // Tried once, as when the session ends: what did not come off is reported.
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.ramps.0.borrow_mut().failing_writes = 1;
        assert_eq!(b.corrector.release_for_good(&screens, 1, Duration::ZERO).len(), 1);
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn a_display_is_asked_for_what_it_was_last_sent_toward_until_it_is_handed_back() {
        let mut b = bench();
        assert_eq!(b.corrector.asked(&b.screen.id), None);
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::On), "before any of it shows");
        b.step(FADE / 4);
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0 + FADE / 4).unwrap();
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::Off), "turned round");
        assert!(b.step(FADE));
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::Off), "and once it is there");
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::On));

        b.corrector.release(&b.screen).unwrap();
        assert_eq!(b.corrector.asked(&b.screen.id), None);
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        assert!(b.corrector.release_all().is_empty());
        assert_eq!(b.corrector.asked(&b.screen.id), None);
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.update_displays(&[]);
        assert_eq!(b.corrector.asked(&b.screen.id), None, "the display is gone");
    }

    #[test]
    fn taking_a_display_back_ends_its_fade() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        b.step(FADE / 2);
        b.corrector.release(&b.screen).unwrap();
        assert!(b.shown().is_identity());
        let written = b.written();
        assert!(b.step(FADE));
        assert_eq!(b.written(), written, "nothing more is written");
    }

    #[test]
    fn a_correction_windows_reset_is_not_written_back_to_be_faded_off() {
        // Before the fade starts: a game took the display, and Windows put identity there.
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.leave(GammaRamp::IDENTITY);
        let written = b.written();
        assert!(!b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap(), "nothing is left to fade");
        assert!(b.step(FADE));
        assert!(b.only_identity_since(written));
        assert!(!b.corrector.owes_identity());

        // In the middle of the fade: it ends there.
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        b.leave(GammaRamp::IDENTITY);
        let written = b.written();
        assert!(b.step(FADE / 2));
        assert!(b.only_identity_since(written));
        assert!(b.shown().is_identity());
        assert!(!b.corrector.owes_identity());
    }

    #[test]
    fn a_correction_fading_on_carries_on_over_a_reset() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        b.leave(GammaRamp::IDENTITY);
        assert!(!b.step(FADE / 2));
        assert!(b.depth() > 0);
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn a_fading_display_is_left_to_its_fade_by_the_guard() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        b.leave(GammaRamp::IDENTITY);
        let written = b.written();
        assert_eq!(b.corrector.verify_and_restore(|_| false), 0);
        assert_eq!(b.written(), written, "what is fading off is not put back");
    }

    #[test]
    fn a_write_that_fails_ends_the_fade_and_leaves_the_display_to_be_asked_for_again() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        b.ramps.0.borrow_mut().reject_writes = true;
        let (failed, wait) = b.corrector.step(b.t0 + FADE / 2);
        assert_eq!(failed.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&b.screen.id]);
        assert_eq!(wait, None, "a fade is not carried on through writes that fail");
        assert!(!b.corrector.is_fading());
        assert_eq!(b.corrector.asked(&b.screen.id), None);

        // A correction written at once that fails is not counted as asked for either.
        assert!(b.corrector.apply(&b.screen, Correction::On).is_err());
        assert_eq!(b.corrector.asked(&b.screen.id), None);

        // Asked again once writes go through, it fades on from what the display shows.
        b.ramps.0.borrow_mut().reject_writes = false;
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0 + FADE).unwrap());
        assert!(b.step(FADE * 2));
        assert_eq!(b.shown(), full(200.0));
        assert_eq!(b.corrector.asked(&b.screen.id), Some(Correction::On));
    }

    #[test]
    fn a_display_that_cannot_be_read_has_its_correction_taken_off_at_once() {
        let mut b = bench();
        b.ramps.0.borrow_mut().unreadable = true;
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap(), "on, from nothing");
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(200.0));
        // Written again where it is on (another target curve, say): at once, not faded on again.
        b.corrector.set_target(GammaTarget::Gamma24);
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0 + FADE).unwrap());
        // Off cannot be watched for a reset there, so it is not faded. That identity shows cannot
        // be read back either, which is reported as it always was.
        assert!(b.corrector.fade_to(&b.screen, Correction::Off, b.t0 + FADE).is_err());
        assert!(!b.corrector.is_fading());
        assert!(b.shown().is_identity());

        // The same once a fade is on its way: it ends there.
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        b.ramps.0.borrow_mut().unreadable = true;
        let (_, wait) = b.corrector.step(b.t0 + FADE / 2);
        assert_eq!(wait, None);
        assert!(b.shown().is_identity());
    }

    #[test]
    fn a_correction_that_will_not_come_off_is_left_to_the_guard() {
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.ramps.0.borrow_mut().ignore_writes = true;
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        // The steps do not show, so the fade ends, and identity does not show either.
        let (failed, wait) = b.corrector.step(b.t0 + FADE / 2);
        assert_eq!((failed.len(), wait), (1, None));
        assert!(b.corrector.is_releasing(&b.screen.id));
        assert_eq!(
            b.corrector.asked(&b.screen.id),
            Some(Correction::Off),
            "still asked for: asking again would fade it off all over again"
        );
        // The guard takes it off once the display takes writes.
        b.ramps.0.borrow_mut().ignore_writes = false;
        b.corrector.verify_and_restore(|_| false);
        assert!(b.shown().is_identity());
        assert!(!b.corrector.owes_identity());
    }

    #[test]
    fn a_fade_cut_short_by_dropped_writes_is_still_taken_off() {
        // The display takes the first half of the fade and then drops writes for a moment: the
        // steps after, and the identity the fade ends with once it finds its steps do not show.
        let ms = Duration::from_millis;
        let half = u64::try_from(FADE.as_millis() / 2).unwrap();
        let mut b = bench();
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
        for at in (10..=half).step_by(10) {
            assert!(!b.step(ms(at)));
        }
        b.ramps.0.borrow_mut().ignore_writes = true;
        for at in (half + 10..=half + 50).step_by(10) {
            let _ = b.corrector.step(b.t0 + ms(at));
        }
        b.ramps.0.borrow_mut().ignore_writes = false;
        assert!(!b.corrector.is_fading());
        assert!(b.depth() > full_depth() / 3, "about half the correction is left on the display");
        assert!(b.corrector.is_releasing(&b.screen.id), "and it is known to be a correction of ours");
        // The guard takes it off once the display takes writes.
        b.corrector.verify_and_restore(|_| false);
        assert!(b.shown().is_identity());
        assert!(!b.corrector.owes_identity());
    }

    #[test]
    fn no_run_of_dropped_writes_leaves_a_fade_part_of_the_way() {
        // A fade off loses its display after any step, for any length of time, while the guard
        // checks ten times a second.
        let ms = Duration::from_millis;
        let fade = u64::try_from(FADE.as_millis()).unwrap();
        let mut worst = 0;
        for last_shown in (10..fade).step_by(30) {
            for dropped in [10, 50, 100, fade] {
                let mut b = bench();
                b.corrector.apply(&b.screen, Correction::On).unwrap();
                b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap();
                for at in (10..=1000).step_by(10) {
                    b.ramps.0.borrow_mut().ignore_writes = at > last_shown && at <= last_shown + dropped;
                    if b.corrector.is_fading() {
                        let _ = b.corrector.step(b.t0 + ms(at));
                    }
                    if at % 100 == 0 {
                        b.corrector.verify_and_restore(|_| false);
                    }
                }
                worst = worst.max(b.depth());
                assert!(!b.corrector.owes_identity(), "{last_shown} ms, {dropped} ms");
            }
        }
        // Less than one step of a 10-bit ramp, under 2% of this correction: what is too faint to
        // tell from identity as a driver rounds it.
        assert!(worst < 64, "{worst} of {}", full_depth());
    }

    #[test]
    fn a_step_that_would_be_the_last_ramp_is_written_whole_and_checked() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert!(!b.step(FADE / 2));
        let reads = b.ramps.0.borrow().reads;
        assert_eq!(reads, 1, "one look at the display when the fade began, none for a step");
        // So near the end that the blend is the whole correction already.
        assert!(b.step(FADE * 199 / 200));
        assert_eq!(b.shown(), full(200.0));
        assert!(b.ramps.0.borrow().reads > reads, "read back, as any correction written at once is");
    }

    #[test]
    fn displays_fade_independently() {
        let mut b = bench();
        let other = Display {
            id: DisplayId(r"\\?\DISPLAY#TEST2".to_owned()),
            gdi_name: r"\\.\DISPLAY2".to_owned(),
            ..display(300.0)
        };
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert!(!b.step(FADE / 2));
        b.corrector.fade_to(&other, Correction::On, b.t0 + FADE / 2).unwrap();
        assert!(!b.step(FADE), "one is there, the other half way");
        assert_eq!(b.shown(), full(200.0));
        let half = b.shown_on(&other);
        assert!(!half.is_identity() && half != full(300.0));
        assert!(b.step(FADE * 3 / 2));
        assert_eq!(b.shown_on(&other), full(300.0));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn a_fade_follows_its_display_to_a_new_name() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        assert!(!b.step(FADE / 4));
        let a_quarter = b.shown();
        // The displays are rearranged: the same display, under another GDI name.
        let renamed = Display { gdi_name: r"\\.\DISPLAY7".to_owned(), ..b.screen.clone() };
        b.corrector.update_displays(std::slice::from_ref(&renamed));
        assert!(b.step(FADE));
        assert_eq!(b.shown_on(&renamed), full(200.0));
        assert_eq!(b.shown(), a_quarter, "nothing more goes to whichever display has the old name");
    }

    #[test]
    fn a_new_white_level_reaches_a_fade_at_its_next_step() {
        let mut b = bench();
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        b.step(FADE / 2);
        let written = b.written();
        b.corrector.follow_white_level(&display(300.0)).unwrap();
        assert_eq!(b.written(), written, "nothing is written until that step");
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(300.0));

        // With no fade running, the correction for the new level is written at once.
        b.corrector.follow_white_level(&display(240.0)).unwrap();
        assert_eq!(b.shown(), full(240.0));
    }

    #[test]
    fn easing_starts_and_ends_where_the_fade_does() {
        assert!(ease(0.0).abs() < f64::EPSILON);
        assert!((ease(1.0) - 1.0).abs() < f64::EPSILON);
        assert!((ease(0.5) - 0.5).abs() < f64::EPSILON);
        assert!(ease(0.25) < 0.25 && ease(0.75) > 0.75);
    }
}
