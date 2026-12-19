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

    pub fn apply(&mut self, display: &Display, correction: Correction) -> Result<(), RampError> {
        let ramp = (correction == Correction::On)
            .then(|| GammaRamp::hdr_correction(self.target, display.sdr_white_nits, self.envelope));
        self.gamma.set(display, ramp.as_ref())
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

    /// Restores identity everywhere we wrote. Call on shutdown and pause.
    pub fn release_all(&mut self) -> Vec<(DisplayId, RampError)> {
        self.gamma.release_all()
    }

    /// Restores identity everywhere we wrote, as [`Self::release_all`] does, and on each of
    /// `displays` that shows a correction this app makes though this run did not write it (one a
    /// crashed run left behind), leaving any other ramp alone.
    pub fn release_all_and_leftovers<'a>(
        &mut self,
        displays: impl IntoIterator<Item = &'a Display>,
    ) -> Vec<(DisplayId, RampError)> {
        self.gamma.release_all_and_leftovers(displays)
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
}
