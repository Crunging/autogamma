//! Keeping each display's correction on the hardware.
//!
//! Fullscreen-exclusive games, driver resets, display-mode changes and other gamma tools all
//! overwrite the hardware ramp without telling anyone. Like Gloam's ramp guard, the
//! [`GammaController`] remembers what it wrote to each display, and on every
//! [`verify_and_restore`](GammaController::verify_and_restore) it reads the ramp back (which is
//! cheap) and writes it again when it has drifted.

use std::collections::HashMap;

use tracing::{debug, info, warn};

use crate::displays::{Display, DisplayId};
use crate::lut::{GammaRamp, RAMP_MATCH_TOLERANCE};
use crate::ramp::{self, GdiRamps, RampError};

/// Access to displays' hardware gamma ramps, by GDI name. [`GdiRamps`] is the real thing.
/// Tests substitute a fake.
pub trait RampDevice {
    /// Reads the current ramp of display `gdi_name`.
    fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError>;

    /// Writes `ramp` to display `gdi_name`.
    fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError>;
}

impl RampDevice for GdiRamps {
    fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
        ramp::read_ramp(gdi_name)
    }

    fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
        ramp::write_ramp(gdi_name, ramp)
    }
}

/// Applies gamma ramps to displays and guards them against being overwritten.
///
/// A display is *guarded* from the moment a ramp is [`set`](Self::set) on it until it is set
/// back to `None`, [forgotten](Self::forget) or [released](Self::release_all). While guarded,
/// [`verify_and_restore`](Self::verify_and_restore) re-asserts the ramp whenever the hardware
/// no longer holds it.
///
/// Nothing is restored on drop, because writing hardware during unwinding is the wrong time
/// for side effects. Call [`release_all`](Self::release_all) on shutdown.
#[derive(Debug)]
pub struct GammaController<D = GdiRamps> {
    device: D,
    guarded: HashMap<DisplayId, Guard>,
}

/// What the controller wrote to a display and still has to keep there.
#[derive(Debug)]
struct Guard {
    /// Where the ramp goes. It follows the display when the topology renames it.
    gdi_name: String,
    ramp: GammaRamp,
    /// Cleared once a restore is not visible on read-back either. Some drivers transform
    /// ramps on write, and re-asserting a ramp that can never match would rewrite (and flash)
    /// the display on every check.
    verifiable: bool,
}

impl GammaController {
    /// A controller driving the real GDI gamma ramps.
    #[must_use]
    pub fn new() -> Self {
        Self::with_device(GdiRamps)
    }
}

impl Default for GammaController {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: RampDevice> GammaController<D> {
    /// A controller driving `device`.
    #[must_use]
    pub fn with_device(device: D) -> Self {
        Self { device, guarded: HashMap::new() }
    }

    /// Puts `ramp` on `display` and guards it, or with `None`, restores the identity ramp and
    /// stops guarding.
    ///
    /// Setting the ramp a display is already guarded with does not write again: a drift since
    /// then is [`verify_and_restore`](Self::verify_and_restore)'s job. `None` always writes
    /// identity, even to a display this controller never touched, so a ramp left behind by a
    /// crashed run is cleared too. Identity also discards any calibration ramp another tool
    /// loaded, so only call this for displays you manage.
    ///
    /// If the write fails, the display is left unguarded. Its state is unknown, and re-asserting
    /// a ramp the caller has moved on from would be wrong.
    pub fn set(&mut self, display: &Display, ramp: Option<&GammaRamp>) -> Result<(), RampError> {
        // (Bound up front: tracing's macros import a `display` function that would shadow it.)
        let Display { id, gdi_name, .. } = display;

        let Some(ramp) = ramp else {
            self.guarded.remove(id);
            debug!(display = %id, %gdi_name, "restoring identity ramp");
            return self.device.write(gdi_name, &GammaRamp::IDENTITY);
        };

        if let Some(guard) = self.guarded.get(id)
            && guard.ramp == *ramp
            && guard.gdi_name == *gdi_name
        {
            return Ok(());
        }

        let previous = self.guarded.remove(id);
        self.device.write(gdi_name, ramp)?;
        debug!(display = %id, %gdi_name, ?ramp, "applied gamma ramp");
        // A driver that transforms ramps keeps doing so, so keep the previous verdict.
        let verifiable = previous.is_none_or(|guard| guard.verifiable || guard.gdi_name != *gdi_name);
        self.guarded.insert(id.clone(), Guard { gdi_name: gdi_name.clone(), ramp: ramp.clone(), verifiable });
        Ok(())
    }

    /// Reads back every guarded display's ramp and rewrites any that no longer match what was
    /// written, within [`RAMP_MATCH_TOLERANCE`]. Returns how many were rewritten. This is
    /// Gloam's `VerifyAndRestoreRamps`:
    ///
    /// - A display whose ramp cannot be read counts as matching, because a display we cannot
    ///   see is not worth fighting.
    /// - If the read-back still does not match right after a rewrite, the driver transforms
    ///   ramps. The display stays guarded against `set` changes but is no longer verified.
    pub fn verify_and_restore(&mut self) -> usize {
        let mut restored = 0;
        for (id, guard) in self.guarded.iter_mut().filter(|(_, guard)| guard.verifiable) {
            let current = match self.device.read(&guard.gdi_name) {
                Ok(current) => current,
                Err(error) => {
                    debug!(display = %id, %error, "cannot read gamma ramp back; not guarding it this time");
                    continue;
                }
            };
            if current.matches(&guard.ramp, RAMP_MATCH_TOLERANCE) {
                continue;
            }

            info!(
                display = %id,
                gdi_name = %guard.gdi_name,
                deviation = current.max_abs_diff(&guard.ramp),
                "gamma ramp was overwritten externally; restoring"
            );
            if let Err(error) = self.device.write(&guard.gdi_name, &guard.ramp) {
                warn!(display = %id, %error, "could not restore gamma ramp");
                continue;
            }
            restored += 1;

            if let Ok(after) = self.device.read(&guard.gdi_name)
                && !after.matches(&guard.ramp, RAMP_MATCH_TOLERANCE)
            {
                guard.verifiable = false;
                warn!(
                    display = %id,
                    deviation = after.max_abs_diff(&guard.ramp),
                    "gamma ramp read-back never matches what was written; no longer verifying this display"
                );
            }
        }
        restored
    }

    /// Stops guarding `id` without touching its hardware, e.g. once it is disconnected.
    /// Returns whether it was guarded.
    pub fn forget(&mut self, id: &DisplayId) -> bool {
        self.guarded.remove(id).is_some()
    }

    /// Reconciles the guarded displays with a fresh enumeration after a topology change.
    /// Displays that are gone are forgotten, and those whose GDI name changed are followed to
    /// the new name, with read-back verification re-enabled since the driver path may differ.
    pub fn update_displays(&mut self, displays: &[Display]) {
        self.guarded.retain(|id, guard| {
            let Some(current) = displays.iter().find(|candidate| candidate.id == *id) else {
                debug!(display = %id, "display is gone; no longer guarding it");
                return false;
            };
            if current.gdi_name != guard.gdi_name {
                debug!(display = %id, from = %guard.gdi_name, to = %current.gdi_name, "display was renamed");
                guard.gdi_name.clone_from(&current.gdi_name);
                guard.verifiable = true;
            }
            true
        });
    }

    /// Restores identity on every guarded display and stops guarding all of them. Call this on
    /// shutdown. Returns the displays whose restore failed.
    pub fn release_all(&mut self) -> Vec<(DisplayId, RampError)> {
        self.guarded
            .drain()
            .filter_map(|(id, guard)| match self.device.write(&guard.gdi_name, &GammaRamp::IDENTITY) {
                Ok(()) => {
                    debug!(display = %id, "restored identity ramp");
                    None
                }
                Err(error) => {
                    warn!(display = %id, %error, "could not restore identity ramp");
                    Some((id, error))
                }
            })
            .collect()
    }

    /// The ramp `id` is guarded with, if any.
    #[must_use]
    pub fn applied(&self, id: &DisplayId) -> Option<&GammaRamp> {
        self.guarded.get(id).map(|guard| &guard.ramp)
    }

    /// Whether `id` is guarded and its read-back is still verified (see
    /// [`verify_and_restore`](Self::verify_and_restore)). `None` if it is not guarded.
    #[must_use]
    pub fn is_verifiable(&self, id: &DisplayId) -> Option<bool> {
        self.guarded.get(id).map(|guard| guard.verifiable)
    }

    /// The displays currently guarded, in no particular order.
    pub fn guarded(&self) -> impl Iterator<Item = &DisplayId> {
        self.guarded.keys()
    }

    /// The ramp device.
    #[must_use]
    pub const fn device(&self) -> &D {
        &self.device
    }

    /// The ramp device, mutably.
    #[must_use]
    pub const fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::displays::Rect;
    use crate::lut::{GammaTarget, RAMP_SIZE};

    /// Simulated ramp hardware. Never touches a real display.
    #[derive(Default)]
    struct FakeRamps {
        hardware: HashMap<String, GammaRamp>,
        writes: Vec<(String, GammaRamp)>,
        /// Applied to every written ramp, like a driver that quantizes or remaps.
        transform: Option<fn(&GammaRamp) -> GammaRamp>,
        unreadable: bool,
        reject_writes: bool,
    }

    impl FakeRamps {
        fn on(&self, gdi_name: &str) -> &GammaRamp {
            self.hardware.get(gdi_name).unwrap_or(&GammaRamp::IDENTITY)
        }
    }

    impl RampDevice for FakeRamps {
        fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
            if self.unreadable {
                return Err(RampError::Read(gdi_name.to_owned()));
            }
            Ok(self.on(gdi_name).clone())
        }

        fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
            if self.reject_writes {
                return Err(RampError::Write(gdi_name.to_owned()));
            }
            self.writes.push((gdi_name.to_owned(), ramp.clone()));
            let stored = self.transform.map_or_else(|| ramp.clone(), |transform| transform(ramp));
            self.hardware.insert(gdi_name.to_owned(), stored);
            Ok(())
        }
    }

    fn display(n: u8) -> Display {
        Display {
            id: DisplayId(format!(r"\\?\DISPLAY#TEST{n}")),
            gdi_name: format!(r"\\.\DISPLAY{n}"),
            friendly_name: format!("Test {n}"),
            hmonitor: isize::from(n),
            rect: Rect::default(),
            hdr: true,
            sdr_white_nits: 203.0,
            gpu: crate::GpuVendor::Nvidia,
        }
    }

    fn correction() -> GammaRamp {
        GammaRamp::hdr_correction(GammaTarget::Gamma22, 203.0, true)
    }

    fn controller() -> GammaController<FakeRamps> {
        GammaController::with_device(FakeRamps::default())
    }

    #[test]
    fn set_writes_and_guards() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        assert_eq!(ctl.device().on(&d1.gdi_name), &correction());
        assert_eq!(ctl.applied(&d1.id), Some(&correction()));
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
    }

    #[test]
    fn setting_the_same_ramp_again_does_not_rewrite() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d1, Some(&correction())).unwrap();
        assert_eq!(ctl.device().writes.len(), 1);

        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        ctl.set(&d1, Some(&other)).unwrap();
        assert_eq!(ctl.device().writes.len(), 2);
        assert_eq!(ctl.applied(&d1.id), Some(&other));
    }

    #[test]
    fn none_restores_identity_and_stops_guarding() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d1, None).unwrap();
        assert!(ctl.device().on(&d1.gdi_name).is_identity());
        assert_eq!(ctl.applied(&d1.id), None);

        // Unguarded: an external change is left alone.
        ctl.device_mut().hardware.insert(d1.gdi_name.clone(), correction());
        assert_eq!(ctl.verify_and_restore(), 0);
        assert_eq!(ctl.device().on(&d1.gdi_name), &correction());
    }

    #[test]
    fn none_clears_a_display_never_touched() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device_mut().hardware.insert(d1.gdi_name.clone(), correction());
        ctl.set(&d1, None).unwrap();
        assert!(ctl.device().on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn restores_an_overwritten_ramp() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();
        assert_eq!(ctl.verify_and_restore(), 0);

        // A game resets display 1 to identity.
        ctl.device_mut().hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        assert_eq!(ctl.verify_and_restore(), 1);
        assert_eq!(ctl.device().on(&d1.gdi_name), &correction());
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
        assert_eq!(ctl.verify_and_restore(), 0);
    }

    #[test]
    fn tolerates_driver_quantization() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        let mut quantized = correction();
        for word in &mut quantized.green {
            *word &= !0x3f; // 10-bit hardware
        }
        ctl.device_mut().hardware.insert(d1.gdi_name.clone(), quantized);
        assert_eq!(ctl.verify_and_restore(), 0);
    }

    #[test]
    fn stops_verifying_a_display_whose_readback_never_matches() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device_mut().transform = Some(|_| GammaRamp::uniform([0x8000; RAMP_SIZE]));
        ctl.set(&d1, Some(&correction())).unwrap();

        // The first check sees a mismatch, rewrites once, and gives up when that does not stick.
        assert_eq!(ctl.verify_and_restore(), 1);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false));
        let writes = ctl.device().writes.len();
        assert_eq!(ctl.verify_and_restore(), 0);
        assert_eq!(ctl.device().writes.len(), writes, "no more rewrites");

        // The verdict survives a new ramp on the same display.
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        ctl.set(&d1, Some(&other)).unwrap();
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false));
    }

    #[test]
    fn unreadable_displays_count_as_matching() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device_mut().hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device_mut().unreadable = true;
        assert_eq!(ctl.verify_and_restore(), 0);
        assert_eq!(ctl.device().writes.len(), 1);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
    }

    #[test]
    fn failed_write_leaves_display_unguarded() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device_mut().reject_writes = true;
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        assert!(matches!(ctl.set(&d1, Some(&other)), Err(RampError::Write(_))));
        assert_eq!(ctl.applied(&d1.id), None);
    }

    #[test]
    fn failed_restore_is_not_counted() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device_mut().hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device_mut().reject_writes = true;
        assert_eq!(ctl.verify_and_restore(), 0);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true), "still guarded, retried next time");
    }

    #[test]
    fn follows_renames_and_forgets_removed_displays() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();

        let mut renamed = d1.clone();
        renamed.gdi_name = r"\\.\DISPLAY7".to_owned();
        ctl.update_displays(std::slice::from_ref(&renamed));
        assert_eq!(ctl.guarded().collect::<Vec<_>>(), [&d1.id]);

        // The ramp is restored through the new name.
        assert_eq!(ctl.verify_and_restore(), 1);
        assert_eq!(ctl.device().on(&renamed.gdi_name), &correction());

        assert!(ctl.forget(&d1.id));
        assert!(!ctl.forget(&d1.id));
    }

    #[test]
    fn release_all_restores_identity_everywhere() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();
        assert!(ctl.release_all().is_empty());
        assert!(ctl.device().on(&d1.gdi_name).is_identity());
        assert!(ctl.device().on(&d2.gdi_name).is_identity());
        assert_eq!(ctl.guarded().count(), 0);
    }

    #[test]
    fn release_all_reports_failures() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device_mut().reject_writes = true;
        let failures = ctl.release_all();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, d1.id);
        assert_eq!(ctl.guarded().count(), 0);
    }
}
