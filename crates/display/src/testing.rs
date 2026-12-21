//! Simulated ramp hardware for tests, here and in crates that drive a [`GammaController`]
//! (the `test-util` feature).
//!
//! [`GammaController`]: crate::GammaController

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::{GammaRamp, RampDevice, RampError};

/// Simulated ramp hardware. Never touches a real display.
#[derive(Debug, Default)]
pub struct FakeRamps {
    pub hardware: HashMap<String, GammaRamp>,
    /// Every accepted write, including ignored and garbled ones.
    pub writes: Vec<(String, GammaRamp)>,
    /// Reads that returned a ramp.
    pub reads: usize,
    /// Applied to every written ramp, like a driver that quantizes or remaps.
    pub transform: Option<fn(&GammaRamp) -> GammaRamp>,
    pub unreadable: bool,
    /// The next this many reads fail, like a display caught mid mode change.
    pub failed_reads: usize,
    pub reject_writes: bool,
    /// The next this many writes fail.
    pub failed_writes: usize,
    /// The next this many writes succeed but leave the hardware as it was, like a display
    /// that is still waking up.
    pub ignore_writes: usize,
    /// The next write lands as this ramp instead, like a driver caught mid mode change.
    pub garble_next: Option<GammaRamp>,
    /// Reads report the last ramp written rather than what the hardware holds, like a driver
    /// that reset the ramp on wake without saying so.
    pub stale_reads: bool,
}

impl FakeRamps {
    /// What display `gdi_name` holds.
    #[must_use]
    pub fn on(&self, gdi_name: &str) -> &GammaRamp {
        self.hardware.get(gdi_name).unwrap_or(&GammaRamp::IDENTITY)
    }
}

impl RampDevice for FakeRamps {
    fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
        if self.unreadable || self.failed_reads > 0 {
            self.failed_reads = self.failed_reads.saturating_sub(1);
            return Err(RampError::Read(gdi_name.to_owned()));
        }
        self.reads += 1;
        let last_written = self.writes.iter().rev().find(|(name, _)| name == gdi_name);
        match last_written {
            Some((_, ramp)) if self.stale_reads => Ok(ramp.clone()),
            _ => Ok(self.on(gdi_name).clone()),
        }
    }

    fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
        if self.reject_writes || self.failed_writes > 0 {
            self.failed_writes = self.failed_writes.saturating_sub(1);
            return Err(RampError::Write(gdi_name.to_owned()));
        }
        self.writes.push((gdi_name.to_owned(), ramp.clone()));
        if self.ignore_writes > 0 {
            self.ignore_writes -= 1;
            return Ok(());
        }
        let stored = self
            .garble_next
            .take()
            .unwrap_or_else(|| self.transform.map_or_else(|| ramp.clone(), |transform| transform(ramp)));
        self.hardware.insert(gdi_name.to_owned(), stored);
        Ok(())
    }
}

/// For a test that keeps a handle on the fake a controller owns.
impl RampDevice for Rc<RefCell<FakeRamps>> {
    fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
        self.borrow_mut().read(gdi_name)
    }

    fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
        self.borrow_mut().write(gdi_name, ramp)
    }
}

/// What a driver that keeps `bits` bits per entry reads `ramp` back as, cutting the rest off
/// or (`round`) rounding to the nearest.
#[must_use]
pub fn kept_bits(mut ramp: GammaRamp, bits: u32, round: bool) -> GammaRamp {
    let step = 1_u32 << (16 - bits);
    for word in ramp.red.iter_mut().chain(&mut ramp.green).chain(&mut ramp.blue) {
        let kept = (u32::from(*word) + if round { step / 2 } else { 0 }) / step * step;
        *word = u16::try_from(kept).unwrap_or(u16::MAX - (u16::MAX % u16::try_from(step).unwrap_or(1)));
    }
    ramp
}
