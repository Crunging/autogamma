//! The HDR gamma correction, for both places a driver may apply a gamma ramp.
//!
//! Microsoft leaves `SetDeviceGammaRamp` undefined while a display outputs HDR, so where the
//! ramp sits in the display pipeline is the driver's choice (see [`RampDomain`]):
//!
//! - [`hdr_correction_lut`] is for a ramp applied to the final PQ signal. It is pure `f64`
//!   arithmetic, ported operation for operation from Gloam's `LutGenerator.cs` (the HDR branch of
//!   `GenerateLutInternal` with default calibration), `TransferFunctions.cs` and
//!   `NativeGammaRamp.cs`. Each expression keeps Gloam's operand order, so every intermediate
//!   rounds the same way. The `gloam_parity` integration test checks the results bit for bit
//!   against values dumped from Gloam itself.
//! - [`sdr_signal_correction_lut`] is for a ramp applied to SDR values before the driver encodes
//!   PQ. Gloam has no equivalent; it is derived here from the same model.

#![forbid(unsafe_code)]

mod gamma_ramp;
pub mod transfer;

use std::fmt;

pub use gamma_ramp::{GDI_ENVELOPE_HALF_RANGE, GammaRamp, RAMP_MATCH_TOLERANCE, RAMP_SIZE, gdi_envelope};

use transfer::{clamp_finite, dotnet_max, pq_eotf, pq_inverse_eotf, srgb_inverse_eotf};

/// Number of points in a correction LUT (Gloam's resolution; resampled to [`RAMP_SIZE`]).
pub const LUT_SIZE: usize = 1024;

/// SDR white level assumed when Windows does not report one (Gloam's default).
pub const DEFAULT_SDR_WHITE_NITS: f64 = 200.0;
/// Lowest SDR white level [`sanitize_sdr_white`] lets through.
pub const MIN_SDR_WHITE_NITS: f64 = 40.0;
/// Highest SDR white level [`sanitize_sdr_white`] lets through.
pub const MAX_SDR_WHITE_NITS: f64 = 1000.0;

/// The power-law display response SDR content is corrected to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GammaTarget {
    /// Gamma 2.2: what SDR PC content is mastered for. The right choice almost always.
    #[default]
    Gamma22,
    /// Gamma 2.4 (BT.1886 with zero black): darker shadows, for video graded in a dark room.
    Gamma24,
}

impl GammaTarget {
    /// The exponent of the power law.
    #[must_use]
    pub const fn exponent(self) -> f64 {
        match self {
            Self::Gamma22 => 2.2,
            Self::Gamma24 => 2.4,
        }
    }
}

impl fmt::Display for GammaTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Gamma22 => "gamma 2.2",
            Self::Gamma24 => "gamma 2.4",
        })
    }
}

/// Where a driver applies the hardware gamma ramp while Windows outputs HDR.
///
/// Windows composes an HDR desktop in linear light and the GPU's display engine encodes it as
/// PQ for the cable. The gamma ramp is a lookup table in that same display engine, and Microsoft
/// does not define whether it comes before or after the PQ encoding, so the same ramp does
/// different things on different drivers. A ramp built for the wrong domain crushes or lifts
/// shadows instead of correcting them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RampDomain {
    /// The ramp reshapes the final PQ (HDR10) signal: [`hdr_correction_lut`]. This is what Gloam
    /// assumes, and how both NVIDIA and AMD drivers behave (measured with a flicker-matching test on
    /// an RTX 50-series card and a Radeon, December 2026).
    #[default]
    PqSignal,
    /// The ramp reshapes SDR values (sRGB-encoded, relative to SDR white) before the driver
    /// encodes PQ: [`sdr_signal_correction_lut`]. Once reported for AMD drivers, but AMD measures
    /// as [`Self::PqSignal`]; no driver is known to do this. Kept for the tool that measures it.
    SdrSignal,
}

impl RampDomain {
    /// Every domain, in declaration order.
    pub const ALL: [Self; 2] = [Self::PqSignal, Self::SdrSignal];
}

impl fmt::Display for RampDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PqSignal => "HDR signal",
            Self::SdrSignal => "SDR signal",
        })
    }
}

/// Clamps an SDR white level to the range Gloam accepts, and replaces a non-finite one with
/// [`DEFAULT_SDR_WHITE_NITS`] (Gloam's `MonitorInfo.SanitizeSdrWhiteLevel`).
#[must_use]
pub fn sanitize_sdr_white(nits: f64) -> f64 {
    clamp_finite(nits, MIN_SDR_WHITE_NITS, MAX_SDR_WHITE_NITS, DEFAULT_SDR_WHITE_NITS)
}

/// Computes the 1024-point HDR correction LUT for a display whose SDR content brightness is
/// `sdr_white_nits`.
///
/// Entry `i` maps the PQ code value `i / 1023` to the corrected PQ code value (both normalized
/// to `[0, 1]`):
///
/// - **At or below SDR white**, the luminance is decoded as Windows encoded it (inverse
///   piecewise sRGB relative to SDR white), re-decoded with `target`'s power law, and encoded
///   back to PQ.
/// - **Above SDR white** (HDR headroom), the output is the input passed through, plus the tiny
///   residual the SDR curve leaves at white, faded out with a smoothstep toward peak. Gloam does
///   the same so the curve stays continuous at white, and this port keeps the blend to stay
///   bit-identical.
///
/// `sdr_white_nits` goes through [`sanitize_sdr_white`] first, as Gloam does when it reads the
/// level from Windows. The function is therefore total. For every white level in Gloam's
/// accepted range the result equals `LutGenerator.GenerateLut(mode, white, Default, isHdr:
/// true).R` bit for bit.
#[must_use]
pub fn hdr_correction_lut(target: GammaTarget, sdr_white_nits: f64) -> [f64; LUT_SIZE] {
    // Gloam carries a black level through the formulas. It is zero for the plain correction,
    // and the term is kept anyway so the expression trees (and their roundings) match.
    const BLACK_NITS: f64 = 0.0;
    // `LUT_SIZE - 1`, the denominator Gloam normalizes indices with.
    const LAST_INDEX: f64 = 1023.0;

    let white = sanitize_sdr_white(sdr_white_nits);
    let gamma = target.exponent();
    let pq_sdr_white = pq_inverse_eotf(white);
    // Gloam's `ComputeHeadroomTarget` without dimming or boost is a plain PQ re-encode.
    let headroom_target = pq_inverse_eotf;
    let headroom_white_signal = headroom_target(white);

    let mut lut = [0.0; LUT_SIZE];
    for (entry, index) in lut.iter_mut().zip(0_u16..) {
        let normalized = f64::from(index) / LAST_INDEX;
        let nits = pq_eotf(normalized);

        let srgb_signal = srgb_inverse_eotf(nits, white, BLACK_NITS);
        let corrected_nits = BLACK_NITS + (white - BLACK_NITS) * srgb_signal.powf(gamma);
        let corrected = pq_inverse_eotf(corrected_nits);

        *entry = if nits <= white {
            corrected
        } else {
            let headroom_signal = headroom_target(nits);
            let t = (normalized - pq_sdr_white) / dotnet_max(1.0 - pq_sdr_white, 1e-9);
            let t = clamp_finite(t, 0.0, 1.0, 0.0);
            let blend = t * t * (3.0 - 2.0 * t);
            headroom_signal + (corrected - headroom_white_signal) * (1.0 - blend)
        };
    }
    lut
}

/// Computes the correction for a driver that applies the ramp to SDR values
/// ([`RampDomain::SdrSignal`]), one entry per hardware ramp entry.
///
/// There, the ramp's input is the sRGB-encoded value Windows produced (relative to SDR white),
/// and the driver decodes the ramp's output with the piecewise sRGB curve on its way to PQ. To
/// display input `x` as `target`'s power law would, the output must decode to `x^γ`, so entry
/// `i` is `srgb_oetf((i / 255)^γ)`. The SDR white level cancels out, so unlike
/// [`hdr_correction_lut`] this does not depend on it.
///
/// Values above SDR white (HDR headroom) cannot be expressed in this domain. The last entry is
/// 1, so a driver that extends the ramp past it leaves the headroom as it was.
#[must_use]
pub fn sdr_signal_correction_lut(target: GammaTarget) -> [f64; RAMP_SIZE] {
    let gamma = target.exponent();
    let mut lut = [0.0; RAMP_SIZE];
    for (entry, index) in lut.iter_mut().zip(0_u8..=u8::MAX) {
        *entry = transfer::srgb_oetf((f64::from(index) / 255.0).powf(gamma));
    }
    lut
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITES: [f64; 6] = [40.0, 80.0, 203.0, 240.0, 480.0, 1000.0];
    const TARGETS: [GammaTarget; 2] = [GammaTarget::Gamma22, GammaTarget::Gamma24];

    #[test]
    fn sanitize_clamps_and_defaults() {
        assert_eq!(sanitize_sdr_white(203.0).to_bits(), 203.0_f64.to_bits());
        assert_eq!(sanitize_sdr_white(10.0).to_bits(), MIN_SDR_WHITE_NITS.to_bits());
        assert_eq!(sanitize_sdr_white(5000.0).to_bits(), MAX_SDR_WHITE_NITS.to_bits());
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(sanitize_sdr_white(bad).to_bits(), DEFAULT_SDR_WHITE_NITS.to_bits());
        }
    }

    #[test]
    fn lut_is_monotonic_and_anchored() {
        for target in TARGETS {
            for white in WHITES {
                let lut = hdr_correction_lut(target, white);
                assert_eq!(lut[0].to_bits(), 0.0_f64.to_bits(), "{target} @ {white}: black moved");
                assert!(lut.windows(2).all(|w| w[0] <= w[1]), "{target} @ {white}: not monotonic");
                assert!((lut[LUT_SIZE - 1] - 1.0).abs() < 1e-12, "{target} @ {white}: peak moved");
            }
        }
    }

    #[test]
    fn redecodes_sdr_range_and_passes_headroom_through() {
        for target in TARGETS {
            for white in WHITES {
                let lut = hdr_correction_lut(target, white);
                for (&out, index) in lut.iter().zip(0_u16..) {
                    let input = f64::from(index) / 1023.0;
                    let nits = pq_eotf(input);
                    if nits <= white {
                        // What Windows encoded, displayed through the target power law instead.
                        let signal = transfer::srgb_oetf(nits / white);
                        let expected = white * signal.powf(target.exponent());
                        let actual = pq_eotf(out);
                        assert!(
                            (actual - expected).abs() <= expected * 1e-9 + 1e-12,
                            "{target} @ {white}: entry {index} shows {actual} nits, want {expected}"
                        );
                        // Piecewise sRGB lifts shadows relative to any pure power law.
                        if signal > 0.0 && signal < 0.2 {
                            assert!(out < input, "{target} @ {white}: shadow entry {index} not darker");
                        }
                    } else {
                        // Only the rounding residual of the sRGB curve at 1.0 is left above white.
                        assert!((out - input).abs() < 1e-9, "{target} @ {white}: entry {index} moved");
                    }
                }
            }
        }
    }

    #[test]
    fn gamma24_is_darker_than_gamma22() {
        let g22 = hdr_correction_lut(GammaTarget::Gamma22, 203.0);
        let g24 = hdr_correction_lut(GammaTarget::Gamma24, 203.0);
        assert!(g22.iter().zip(&g24).all(|(a, b)| b <= a));
        assert!(g22.iter().zip(&g24).any(|(a, b)| b < a));
    }

    #[test]
    fn sdr_signal_lut_decodes_to_the_power_law() {
        for target in TARGETS {
            let lut = sdr_signal_correction_lut(target);
            assert_eq!(lut[0].to_bits(), 0.0_f64.to_bits(), "{target}: black moved");
            assert!((lut[RAMP_SIZE - 1] - 1.0).abs() < 1e-12, "{target}: white moved");
            assert!(lut.windows(2).all(|w| w[0] < w[1]), "{target}: not strictly increasing");
            for (&out, index) in lut.iter().zip(0..=u8::MAX) {
                let input = f64::from(index) / 255.0;
                let shown = transfer::srgb_eotf(out);
                let wanted = input.powf(target.exponent());
                assert!(
                    (shown - wanted).abs() <= 1e-12,
                    "{target}: entry {index} shows {shown}, want {wanted}"
                );
                // Piecewise sRGB lifts shadows relative to any pure power law.
                if input > 0.0 && input < 0.2 {
                    assert!(out < input, "{target}: shadow entry {index} not darker");
                }
            }
        }
    }

    #[test]
    fn white_level_is_sanitized() {
        let clamped = hdr_correction_lut(GammaTarget::Gamma22, 20.0);
        let floor = hdr_correction_lut(GammaTarget::Gamma22, MIN_SDR_WHITE_NITS);
        assert!(clamped.iter().zip(&floor).all(|(a, b)| a.to_bits() == b.to_bits()));

        let nan = hdr_correction_lut(GammaTarget::Gamma22, f64::NAN);
        let default = hdr_correction_lut(GammaTarget::Gamma22, DEFAULT_SDR_WHITE_NITS);
        assert!(nan.iter().zip(&default).all(|(a, b)| a.to_bits() == b.to_bits()));
    }
}
