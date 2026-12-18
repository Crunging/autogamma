//! Reading and writing a display's GDI hardware gamma ramp.
//!
//! The ramp is addressed by the display's GDI source name (`\\.\DISPLAYn`, see
//! [`Display::gdi_name`](crate::Display::gdi_name)). Writing it changes what the screen shows
//! immediately. [`GammaController`](crate::GammaController) decides when to write.

use std::ptr;
use std::sync::OnceLock;

use tracing::{debug, warn};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};
use windows::core::{PCWSTR, w};

use crate::lut::GammaRamp;
use crate::win::{size_of_u32, to_wide_nul};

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
    /// `SetDeviceGammaRamp` failed. Most often an entry lies outside Windows' gamma-range
    /// envelope ([`gdi_envelope`](crate::lut::gdi_envelope)) and the range is not unlocked.
    #[error("{0} rejected the gamma ramp")]
    Write(String),
    /// `SetDeviceGammaRamp` succeeded, but read-back shows another ramp. Most often a busy driver
    /// or a display still waking up dropped the write, and the ramp from before is still there.
    #[error("{0} accepted the gamma ramp but does not show it")]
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
///
/// Unless [`gamma_range_unlocked`], Windows rejects a ramp that does not
/// [fit the GDI envelope](GammaRamp::fits_gdi_envelope). Build ramps with
/// `envelope = !gamma_range_unlocked()` to get the closest accepted one instead.
pub fn write_ramp(gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
    let dc = DisplayDc::open(gdi_name)?;
    // SAFETY: `dc` is a live display DC. `GammaRamp` is `#[repr(C)]` `[[u16; 256]; 3]`, exactly
    // the buffer SetDeviceGammaRamp reads, and the pointer covers the whole struct.
    let ok = unsafe { SetDeviceGammaRamp(dc.0, ptr::from_ref(ramp).cast()) };
    if ok.as_bool() { Ok(()) } else { Err(RampError::Write(gdi_name.to_owned())) }
}

/// Whether Windows' gamma-range validation is disabled: the well-known
/// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ICM\GdiIcmGammaRange` DWORD is `0x100`
/// (the unlock f.lux and Argyll document). Gloam does the same check.
///
/// Read once and cached for the life of the process, because the setting only takes effect
/// after the user signs out anyway.
pub fn gamma_range_unlocked() -> bool {
    static UNLOCKED: OnceLock<bool> = OnceLock::new();
    *UNLOCKED.get_or_init(|| {
        let unlocked = read_gamma_range_unlock();
        debug!(unlocked, "GdiIcmGammaRange probed");
        unlocked
    })
}

fn read_gamma_range_unlock() -> bool {
    const UNLOCKED: u32 = 0x100;
    let mut value = 0_u32;
    let mut size = size_of_u32::<u32>();
    // SAFETY: the key and value names are NUL-terminated literals. RRF_RT_REG_DWORD restricts the
    // read to a REG_DWORD, which fits the 4-byte `value` whose size `size` reports.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ICM"),
            w!("GdiIcmGammaRange"),
            RRF_RT_REG_DWORD,
            None,
            Some(ptr::from_mut(&mut value).cast()),
            Some(&raw mut size),
        )
    };
    match status {
        ERROR_SUCCESS => value == UNLOCKED,
        ERROR_FILE_NOT_FOUND => false,
        error => {
            warn!(code = error.0, "could not read GdiIcmGammaRange; assuming the gamma range is locked");
            false
        }
    }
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
