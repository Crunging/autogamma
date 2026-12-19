//! Turning per-display corrections into hardware gamma ramps.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use autogamma_core::policy::Correction;
use autogamma_display::{
    Display, DisplayId, GammaController, GammaRamp, GammaTarget, GdiRamps, RampDevice, RampError,
    gamma_range_unlocked,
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
    /// GDI rejects ramps outside a band around identity unless `GdiIcmGammaRange` unlocks it.
    envelope: bool,
    /// How long a correction takes to come on or go off where it is faded
    /// ([`fade_to`](Self::fade_to)). Zero: it is not faded.
    fade: Duration,
    fades: Vec<Fade>,
    /// What each display was last asked to show, whether or not it shows it yet. A display that
    /// was handed back, or never asked for anything, has no entry.
    asked: HashMap<DisplayId, Correction>,
}

/// A correction on its way on or off a display.
#[derive(Debug)]
struct Fade {
    /// The display as last heard of: its white level decides the ramp.
    display: Display,
    /// How much of the correction shows: none of it at 0, all of it at 1.
    level: f64,
    toward: Correction,
    /// When `level` was last moved on.
    moved: Instant,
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
        let envelope = !gamma_range_unlocked();
        tracing::debug!(%target, envelope, "gamma corrector ready");
        Self {
            gamma: GammaController::new(),
            target,
            envelope,
            fade: Duration::ZERO,
            fades: Vec::new(),
            asked: HashMap::new(),
        }
    }
}

impl<D: RampDevice> Corrector<D> {
    /// Changes the target curve. The caller re-applies every display afterwards.
    pub fn set_target(&mut self, target: GammaTarget) {
        self.target = target;
    }

    /// Sets how long a faded correction takes to come on or go off. Zero: nothing is faded.
    pub fn set_fade(&mut self, fade: Duration) {
        self.fade = fade;
    }

    /// Makes `display` show `correction` at once, ending any fade there.
    pub fn apply(&mut self, display: &Display, correction: Correction) -> Result<(), RampError> {
        self.fades.retain(|fade| fade.display.id != display.id);
        self.asked.insert(display.id.clone(), correction);
        self.write(display, correction)
    }

    /// Makes `display` show `correction` gradually, if a fade time is set and the display does not
    /// show it already: [`step`](Self::step) then carries it there, and this returns `true`.
    /// Otherwise this is [`apply`](Self::apply). A fade already running there carries on from
    /// where it is, turned round if need be.
    pub fn fade_to(
        &mut self,
        display: &Display,
        correction: Correction,
        now: Instant,
    ) -> Result<bool, RampError> {
        if self.fade.is_zero() {
            return self.apply(display, correction).map(|()| false);
        }
        self.asked.insert(display.id.clone(), correction);
        if let Some(fade) = self.fades.iter_mut().find(|fade| fade.display.id == display.id) {
            fade.display = display.clone();
            fade.toward = correction;
            return Ok(true);
        }
        // The whole correction shows where this run wrote it, and where an earlier run that was
        // killed left it: that one is carried on from, not faded on again from nothing.
        let whole = self.correction(display);
        let shows = self.gamma.applied(&display.id).is_some() || self.gamma.shows(display, &whole);
        let level = if shows { 1.0 } else { 0.0 };
        let fade =
            Fade { display: display.clone(), level, toward: correction, moved: now, started: now, steps: 0 };
        if fade.arrived() {
            return self.write(display, correction).map(|()| false);
        }
        self.fades.push(fade);
        Ok(true)
    }

    /// Carries every fade on to where it should be at `now`. Returns the displays whose fade could
    /// not be finished, each with why (as when [`apply`](Self::apply) fails), and how long until
    /// the next step: `None` once no fade is left.
    pub fn step(&mut self, now: Instant) -> (Vec<(DisplayId, RampError)>, Option<Duration>) {
        let mut failed = Vec::new();
        for mut fade in std::mem::take(&mut self.fades) {
            let part = if self.fade.is_zero() {
                1.0
            } else {
                now.saturating_duration_since(fade.moved).as_secs_f64() / self.fade.as_secs_f64()
            };
            fade.moved = now;
            fade.steps += 1;
            fade.level = match fade.toward {
                Correction::On => (fade.level + part).min(1.0),
                Correction::Off => (fade.level - part).max(0.0),
            };
            if fade.arrived() {
                tracing::debug!(
                    display = %fade.display.id,
                    toward = %fade.toward,
                    steps = fade.steps,
                    took = ?now.saturating_duration_since(fade.started),
                    "fade finished"
                );
                if let Err(error) = self.write(&fade.display, fade.toward) {
                    failed.push((fade.display.id, error));
                }
                continue;
            }
            let ramp = GammaRamp::IDENTITY.blend(&self.correction(&fade.display), ease(fade.level));
            if let Err(error) = self.gamma.set(&fade.display, Some(&ramp)) {
                // The next step writes over it.
                tracing::debug!(display = %fade.display.id, %error, "a fade step did not take");
            }
            self.fades.push(fade);
        }
        (failed, (!self.fades.is_empty()).then_some(FADE_STEP))
    }

    /// `display`'s SDR white level changed while its correction is on: writes the correction for
    /// the new level. A fade running there takes the new level from its next step instead.
    pub fn follow_white_level(&mut self, display: &Display) -> Result<(), RampError> {
        if let Some(fade) = self.fades.iter_mut().find(|fade| fade.display.id == display.id) {
            fade.display = display.clone();
            return Ok(());
        }
        self.write(display, Correction::On)
    }

    /// Re-asserts ramps something else overwrote (fullscreen games, driver resets, other tools),
    /// but not on a display `held` names. A correction that would not come off is retried on every
    /// display, held or not.
    pub fn verify_and_restore(&mut self, held: impl Fn(&DisplayId) -> bool) -> usize {
        self.gamma.verify_and_restore_unless(Instant::now(), held)
    }

    /// Writes every correction again, for after a wake, an unlock or a display powering on, when
    /// a driver may have dropped a ramp without read-back showing it.
    pub fn reassert(&mut self) -> usize {
        self.gamma.reassert(Instant::now())
    }

    /// Starts the pacing of pending rewrites over, for once display events settle: a display
    /// that ignored writes may take them again.
    pub fn restart_retries(&mut self) {
        self.gamma.restart_retries();
    }

    /// Follows a topology change: forgets displays that are gone.
    pub fn update_displays(&mut self, displays: &[Display]) {
        self.fades.retain(|fade| displays.iter().any(|display| display.id == fade.display.id));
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
    /// whether or not it shows it yet: a fade may be on its way there, or a write being retried.
    /// `None` once the display is handed back.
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
        GammaRamp::hdr_correction(self.target, display.sdr_white_nits, self.envelope)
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

    const FADE: Duration = Duration::from_millis(200);

    #[derive(Debug, Default)]
    struct State {
        shown: HashMap<String, GammaRamp>,
        writes: usize,
    }

    /// Ramps held in memory. Never touches a real display.
    #[derive(Clone, Debug, Default)]
    struct Ramps(Rc<RefCell<State>>);

    impl RampDevice for Ramps {
        fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
            Ok(self.0.borrow().shown.get(gdi_name).cloned().unwrap_or(GammaRamp::IDENTITY))
        }

        fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
            let mut state = self.0.borrow_mut();
            state.writes += 1;
            state.shown.insert(gdi_name.to_owned(), ramp.clone());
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

    fn bench(fade: Duration) -> Bench {
        let ramps = Ramps::default();
        let corrector = Corrector {
            gamma: GammaController::with_device(ramps.clone()),
            target: GammaTarget::Gamma22,
            envelope: true,
            fade,
            fades: Vec::new(),
            asked: HashMap::new(),
        };
        Bench { corrector, ramps, screen: display(200.0), t0: Instant::now() }
    }

    impl Bench {
        /// Puts `ramp` on the display as an earlier run would have left it.
        fn leave(&self, ramp: GammaRamp) {
            self.ramps.0.borrow_mut().shown.insert(self.screen.gdi_name.clone(), ramp);
        }

        /// What the display shows now.
        fn shown(&self) -> GammaRamp {
            self.ramps.clone().read(&self.screen.gdi_name).unwrap()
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
        GammaRamp::hdr_correction(GammaTarget::Gamma22, white, true)
    }

    fn full_depth() -> u16 {
        full(200.0).max_abs_diff(&GammaRamp::IDENTITY)
    }

    #[test]
    fn with_no_fade_time_a_correction_shows_at_once() {
        let mut b = bench(Duration::ZERO);
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.shown(), full(200.0));
        assert!(b.step(Duration::ZERO));
    }

    #[test]
    fn a_correction_fades_on_over_the_fade_time_and_ends_exact() {
        let mut b = bench(FADE);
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
        let mut b = bench(FADE);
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
        let mut b = bench(FADE);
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
        let mut b = bench(FADE);
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        b.step(FADE / 2);
        assert!(b.corrector.fade_to(&b.screen, Correction::On, b.t0 + FADE * 3 / 4).unwrap());
        assert!(b.step(FADE));
        assert_eq!(b.shown(), full(200.0));
    }

    #[test]
    fn what_a_display_already_shows_is_not_faded_to() {
        let mut b = bench(FADE);
        assert!(!b.corrector.fade_to(&b.screen, Correction::Off, b.t0).unwrap());
        b.corrector.apply(&b.screen, Correction::On).unwrap();
        // Another target curve for a correction that is on is written at once.
        b.corrector.set_target(GammaTarget::Gamma24);
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.shown(), GammaRamp::hdr_correction(GammaTarget::Gamma24, 200.0, true));
    }

    #[test]
    fn a_correction_an_earlier_run_left_is_carried_on_from() {
        // Kept on: nothing is faded on again from nothing.
        let mut b = bench(FADE);
        b.leave(full(200.0));
        assert!(!b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap());
        assert_eq!(b.shown(), full(200.0));
        assert!(b.corrector.is_correcting(&b.screen.id));

        // Taken off: faded off from all of it.
        let mut b = bench(FADE);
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
    fn a_display_is_asked_for_what_it_was_last_sent_toward_until_it_is_handed_back() {
        let mut b = bench(FADE);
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
        let mut b = bench(FADE);
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        b.step(FADE / 2);
        b.corrector.release(&b.screen).unwrap();
        assert!(b.shown().is_identity());
        let writes = b.ramps.0.borrow().writes;
        assert!(b.step(FADE));
        assert_eq!(b.ramps.0.borrow().writes, writes, "nothing more is written");
    }

    #[test]
    fn a_new_white_level_reaches_a_fade_at_its_next_step() {
        let mut b = bench(FADE);
        b.corrector.fade_to(&b.screen, Correction::On, b.t0).unwrap();
        b.step(FADE / 2);
        b.corrector.follow_white_level(&display(300.0)).unwrap();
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
