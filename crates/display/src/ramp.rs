//! Reading and writing a display's GDI hardware gamma ramp.
//!
//! The ramp is addressed by the display's GDI source name (`\\.\DISPLAYn`, see
//! [`Display::gdi_name`](crate::Display::gdi_name)). Writing it changes what the screen shows
//! immediately. [`GammaController`](crate::GammaController) decides when to write.

use std::ptr;

use tracing::warn;
use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};
use windows::core::PCWSTR;

use crate::lut::GammaRamp;
use crate::win::to_wide_nul;

/// Why a ramp could not be read or written. GDI reports no further detail.
#[derive(Debug, thiserror::Error)]
pub enum RampError {
    /// The name is empty or contains a NUL, so it cannot name a display.
    #[error("{0:?} is not a GDI display name")]
    InvalidDeviceName(String),
    /// `CreateDCW` failed: typically the display was just disconnected or its name changed.
    #[error("could not open a device context for {0}")]
    OpenDevice(String),
    /// `GetDeviceGammaRamp` failed: the driver does not expose a ramp.
    #[error("{0} did not report its gamma ramp")]
    Read(String),
    /// `SetDeviceGammaRamp` failed.
    #[error("{0} rejected the gamma ramp")]
    Write(String),
    /// `SetDeviceGammaRamp` succeeded, but read-back still shows the ramp that was there: a busy
    /// driver or a display still waking up dropped the write.
    #[error("{0} accepted the gamma ramp but still shows the one before")]
    Ignored(String),
}

/// The real GDI ramp hardware, for [`GammaController`](crate::GammaController).
#[derive(Clone, Copy, Debug, Default)]
pub struct GdiRamps;

/// Reads the hardware gamma ramp of the display with GDI name `gdi_name`.
pub fn read_ramp(gdi_name: &str) -> Result<GammaRamp, RampError> {
    let dc = DisplayDc::open(gdi_name)?;
    let mut ramp = GammaRamp::IDENTITY;
    // SAFETY: `dc` is a live display DC. `GammaRamp` is `#[repr(C)]` `[[u16; 256]; 3]`, exactly
    // the buffer GetDeviceGammaRamp fills, and the pointer covers the whole struct.
    let ok = unsafe { GetDeviceGammaRamp(dc.0, ptr::from_mut(&mut ramp).cast()) };
    if ok.as_bool() { Ok(ramp) } else { Err(RampError::Read(gdi_name.to_owned())) }
}

/// Writes `ramp` to the hardware of the display with GDI name `gdi_name`. The screen changes
/// immediately.
pub fn write_ramp(gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
    let dc = DisplayDc::open(gdi_name)?;
    // SAFETY: `dc` is a live display DC. `GammaRamp` is `#[repr(C)]` `[[u16; 256]; 3]`, exactly
    // the buffer SetDeviceGammaRamp reads, and the pointer covers the whole struct.
    let ok = unsafe { SetDeviceGammaRamp(dc.0, ptr::from_ref(ramp).cast()) };
    if ok.as_bool() { Ok(()) } else { Err(RampError::Write(gdi_name.to_owned())) }
}

/// A device context for one display, deleted on drop.
struct DisplayDc(HDC);

impl DisplayDc {
    fn open(gdi_name: &str) -> Result<Self, RampError> {
        let name = to_wide_nul(gdi_name).ok_or_else(|| RampError::InvalidDeviceName(gdi_name.to_owned()))?;
        let name = PCWSTR(name.as_ptr());
        // SAFETY: `name` points to a NUL-terminated UTF-16 string that outlives the call. A null
        // port and no DEVMODE ask for the display's current settings. Naming the display as both
        // driver and device is how Gloam (and dispwin) open a single display.
        let dc = unsafe { CreateDCW(name, name, PCWSTR::null(), None) };
        if dc.is_invalid() { Err(RampError::OpenDevice(gdi_name.to_owned())) } else { Ok(Self(dc)) }
    }
}

impl Drop for DisplayDc {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from CreateDCW, and only this guard deletes it.
        let deleted = unsafe { DeleteDC(self.0) };
        if !deleted.as_bool() {
            warn!("DeleteDC failed for a display device context");
        }
    }
}
