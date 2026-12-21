//! The display side of autogamma: which displays exist, what correction each one needs, and
//! keeping that correction on the hardware.
//!
//! - [`lut`] is a pure, bit-exact port of [Gloam]'s HDR "SDR gamma 2.2/2.4" correction and of
//!   the 256-entry hardware ramp Gloam builds from it.
//! - [`displays`] enumerates the active displays through `QueryDisplayConfig`, with their HDR
//!   state, SDR white level and desktop monitor.
//! - [`ramp`] reads and writes a display's GDI hardware gamma ramp.
//! - [`controller`] remembers the ramp written to each display, puts it back when something
//!   else overwrites it, and restores identity when the correction is switched off.
//!
//! # Why a gamma ramp
//!
//! On an HDR desktop Windows decodes SDR content with the piecewise sRGB curve, while SDR
//! content is mastered for a pure power-law display (gamma 2.2), so shadows come out lifted
//! and washed out. Where the hardware ramp sits while the display outputs HDR is up to the
//! driver. NVIDIA and AMD drivers both apply it to the PQ-encoded output signal (see [`lut`]),
//! where [`hdr_correction_lut`] maps each PQ code value at or below SDR white to the code value
//! that displays it as gamma 2.2 (or 2.4) would, and passes the HDR headroom above SDR white
//! through unchanged.
//!
//! [Gloam]: https://github.com/halideworks/gloam

pub mod controller;
pub mod displays;
pub mod lut;
pub mod ramp;
#[cfg(any(test, feature = "test-util"))]
pub mod testing;
mod win;

pub use controller::{GammaController, RampDevice};
pub use displays::{Display, DisplayId, EnumerateError, Rect, active_displays, display_for_monitor};
pub use lut::{GammaRamp, GammaTarget, hdr_correction_lut, sanitize_sdr_white};
pub use ramp::{GdiRamps, RampError, read_ramp, write_ramp};
