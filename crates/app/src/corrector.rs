//! Turning per-display corrections into hardware gamma ramps.

use std::time::Instant;

use autogamma_core::policy::Correction;
use autogamma_display::{
    Display, DisplayId, GammaController, GammaRamp, GammaTarget, RampError, gamma_range_unlocked,
};

#[derive(Debug)]
pub struct Corrector {
    gamma: GammaController,
    target: GammaTarget,
    /// GDI rejects ramps outside a band around identity unless `GdiIcmGammaRange` unlocks it.
    envelope: bool,
}

impl Corrector {
    #[must_use]
    pub fn new(target: GammaTarget) -> Self {
        let envelope = !gamma_range_unlocked();
        tracing::debug!(%target, envelope, "gamma corrector ready");
        Self { gamma: GammaController::new(), target, envelope }
    }

    /// Changes the target curve. The caller re-applies every display afterwards.
    pub fn set_target(&mut self, target: GammaTarget) {
        self.target = target;
    }

    #[must_use]
    pub const fn target(&self) -> GammaTarget {
        self.target
    }

    /// The ramp `On` means for `display`, at its current SDR white level.
    #[must_use]
    pub fn ramp_for(&self, display: &Display) -> GammaRamp {
        GammaRamp::hdr_correction(self.target, display.sdr_white_nits, self.envelope)
    }

    pub fn apply(&mut self, display: &Display, correction: Correction) -> Result<(), RampError> {
        let ramp = (correction == Correction::On).then(|| self.ramp_for(display));
        self.gamma.set(display, ramp.as_ref())
    }

    /// Re-asserts ramps something else overwrote (fullscreen games, driver resets, other tools).
    pub fn verify_and_restore(&mut self) -> usize {
        self.gamma.verify_and_restore(Instant::now())
    }

    /// Writes every correction again, for after a wake, an unlock or a display powering on, when
    /// a driver may have dropped a ramp without read-back showing it.
    pub fn reassert(&mut self) -> usize {
        self.gamma.reassert(Instant::now())
    }

    /// Tries the correction once more on displays left to another program that kept replacing
    /// it, for after a display change or a resume, when that program may be gone.
    pub fn retry_yielded(&mut self) {
        self.gamma.retry_yielded();
    }

    /// Stops counting the corrections overwritten so far toward leaving a display to another
    /// program: the user switched windows or the displays changed, which explains them.
    pub fn forgive_overwrites(&mut self) {
        self.gamma.forgive_overwrites();
    }

    /// Starts the pacing of pending rewrites over, for once display events settle: a display
    /// that ignored writes may take them again.
    pub fn restart_retries(&mut self) {
        self.gamma.restart_retries();
    }

    /// Follows a topology change: forgets displays that are gone.
    pub fn update_displays(&mut self, displays: &[Display]) {
        self.gamma.update_displays(displays);
    }

    /// Puts identity back on `display` and stops guarding it (it stopped being managed).
    pub fn release(&mut self, display: &Display) -> Result<(), RampError> {
        self.gamma.set(display, None)
    }

    /// Puts identity back on `display` if it shows a correction this app makes, at any target or
    /// SDR white level (one a crashed run left behind, say), and leaves any other ramp alone.
    /// Returns whether it wrote identity.
    pub fn release_if_ours(&mut self, display: &Display) -> Result<bool, RampError> {
        self.gamma.release_if_ours(display)
    }

    /// Restores identity everywhere we wrote, except on displays left to another program. Call on
    /// shutdown and pause.
    pub fn release_all(&mut self) -> Vec<(DisplayId, RampError)> {
        self.gamma.release_all()
    }

    /// Whether any display may hold a ramp of ours, including one whose last write failed.
    #[must_use]
    pub fn owes_identity(&self) -> bool {
        self.gamma.owes_identity()
    }

    /// Whether `id` holds the correction (as far as the last write and read-back know).
    #[must_use]
    pub fn is_correcting(&self, id: &DisplayId) -> bool {
        self.gamma.applied(id).is_some()
    }

    /// Whether taking the correction off `id` failed and is being retried. Until it succeeds the
    /// display most likely still shows the correction.
    #[must_use]
    pub fn is_releasing(&self, id: &DisplayId) -> bool {
        self.gamma.is_releasing(id)
    }

    /// Whether `id` is left to another program that kept replacing the correction. Nothing is
    /// written to it until the correction is tried again.
    #[must_use]
    pub fn is_yielded(&self, id: &DisplayId) -> bool {
        self.gamma.is_yielded(id)
    }
}
