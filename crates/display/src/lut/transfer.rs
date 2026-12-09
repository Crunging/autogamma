//! SMPTE ST 2084 (PQ) and IEC 61966-2-1 (sRGB) transfer functions.
//!
//! These are ported from Gloam's `TransferFunctions.cs` one operation at a time, including how
//! they clamp out-of-range and non-finite inputs, so they round exactly like Gloam. Both
//! implementations rely on the same IEEE-754 operations and the C runtime's `pow`. .NET's
//! `Math.Pow` and Rust's `f64::powf` both end in the Universal CRT's `pow` on Windows, and
//! neither compiler contracts `a * b + c` into a fused multiply-add on its own. Do not
//! "simplify" an expression here (no `mul_add`, no reassociation), because that changes the
//! last bit.

/// PQ `m1` = 2610 / 16384.
const M1: f64 = 2610.0 / 4096.0 / 4.0;
/// PQ `m2` = 2523 / 4096 × 128.
const M2: f64 = 2523.0 / 4096.0 * 128.0;
/// PQ `c1` = 3424 / 4096.
const C1: f64 = 3424.0 / 4096.0;
/// PQ `c2` = 2413 / 4096 × 32.
const C2: f64 = 2413.0 / 4096.0 * 32.0;
/// PQ `c3` = 2392 / 4096 × 32.
const C3: f64 = 2392.0 / 4096.0 * 32.0;

/// Peak luminance of the PQ signal range, in nits.
pub const PQ_PEAK_NITS: f64 = 10_000.0;

/// ST 2084 PQ EOTF: normalized PQ signal `[0, 1]` to absolute luminance in nits `[0, 10000]`.
///
/// Out-of-range input is clamped. Non-finite input decodes as black.
#[must_use]
pub fn pq_eotf(signal: f64) -> f64 {
    let signal = clamp_finite(signal, 0.0, 1.0, 0.0);
    let n = signal.powf(1.0 / M2);
    let numerator = dotnet_max(0.0, n - C1);
    let denominator = C2 - C3 * n;
    if denominator == 0.0 {
        return PQ_PEAK_NITS;
    }
    (numerator / denominator).powf(1.0 / M1) * PQ_PEAK_NITS
}

/// ST 2084 PQ inverse EOTF: absolute luminance in nits `[0, 10000]` to normalized PQ signal.
///
/// Out-of-range input is clamped. Non-finite input encodes as black.
#[must_use]
pub fn pq_inverse_eotf(nits: f64) -> f64 {
    let nits = clamp_finite(nits, 0.0, PQ_PEAK_NITS, 0.0);
    if nits <= 0.0 {
        return 0.0;
    }
    let y = nits / PQ_PEAK_NITS;
    let y_m1 = y.powf(M1);
    let numerator = C1 + C2 * y_m1;
    let denominator = 1.0 + C3 * y_m1;
    (numerator / denominator).powf(M2)
}

/// sRGB OETF (the piecewise encoding): relative linear light `[0, 1]` to sRGB signal `[0, 1]`.
///
/// Out-of-range input is clamped. Non-finite input encodes as black.
#[must_use]
pub fn srgb_oetf(linear: f64) -> f64 {
    let linear = clamp_finite(linear, 0.0, 1.0, 0.0);
    if linear <= 0.003_130_8 { 12.92 * linear } else { 1.055 * linear.powf(1.0 / 2.4) - 0.055 }
}

/// sRGB EOTF (the piecewise decoding): sRGB signal `[0, 1]` to relative linear light `[0, 1]`.
/// The inverse of [`srgb_oetf`].
///
/// Out-of-range input is clamped. Non-finite input decodes as black.
#[must_use]
pub fn srgb_eotf(signal: f64) -> f64 {
    let signal = clamp_finite(signal, 0.0, 1.0, 0.0);
    if signal <= 0.040_45 { signal / 12.92 } else { ((signal + 0.055) / 1.055).powf(2.4) }
}

/// The sRGB signal Windows encodes absolute luminance `linear_nits` as, on a display whose SDR
/// white is `white_nits` and whose black is `black_nits` (Gloam's `SrgbInverseEotf`).
///
/// A non-finite luminance counts as 0. A non-finite or negative white counts as 0. The black
/// level is clamped into `[0, white)`. Degenerate inputs (white not above black) give 0.
#[must_use]
pub fn srgb_inverse_eotf(linear_nits: f64, white_nits: f64, black_nits: f64) -> f64 {
    let linear_nits = if linear_nits.is_finite() { linear_nits } else { 0.0 };
    let white = if white_nits.is_finite() { dotnet_max(white_nits, 0.0) } else { 0.0 };
    let black = clamp_finite(black_nits, 0.0, dotnet_max(white - 1e-12, 0.0), 0.0);
    if white <= black {
        return 0.0;
    }
    srgb_oetf((linear_nits - black) / (white - black))
}

/// Gloam's `ClampFinite`: `fallback` for a non-finite value or an empty range, otherwise .NET
/// `Math.Clamp`.
///
/// `Math.Clamp` is two comparisons, so unlike [`f64::clamp`] it does not panic on NaN bounds:
/// it returns the value unchanged.
pub(crate) fn clamp_finite(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if !value.is_finite() || max < min {
        fallback
    } else if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// .NET's `Math.Max(double, double)`, which is IEEE 754-2019 `maximum`: it propagates NaN and
/// orders `-0.0` below `+0.0`. [`f64::max`] does neither. The structure follows the .NET source.
#[expect(clippy::float_cmp, reason = "exact (in)equality is the IEEE `maximum` definition")]
pub(crate) fn dotnet_max(a: f64, b: f64) -> f64 {
    if a != b {
        if a.is_nan() || b < a { a } else { b }
    } else if b.is_sign_negative() {
        a
    } else {
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: f64, b: f64) -> bool {
        a.to_bits() == b.to_bits()
    }

    #[test]
    fn constants_are_exact() {
        assert!(same(M1, 0.159_301_757_812_5));
        assert!(same(M2, 78.843_75));
        assert!(same(C1, 0.835_937_5));
        assert!(same(C2, 18.851_562_5));
        assert!(same(C3, 18.687_5));
    }

    #[test]
    fn pq_endpoints() {
        assert!(same(pq_eotf(0.0), 0.0));
        assert!((pq_eotf(1.0) - PQ_PEAK_NITS).abs() < 1e-9);
        assert!(same(pq_inverse_eotf(0.0), 0.0));
        assert!((pq_inverse_eotf(PQ_PEAK_NITS) - 1.0).abs() < 1e-15);
        // BT.2408: 203-nit HDR reference white sits at 58% of the PQ signal range.
        assert!((pq_inverse_eotf(203.0) - 0.58).abs() < 1e-3);
    }

    #[test]
    fn pq_round_trips() {
        for nits in [0.01, 0.1, 1.0, 80.0, 203.0, 1000.0, 4000.0, 9999.0] {
            let back = pq_eotf(pq_inverse_eotf(nits));
            assert!((back - nits).abs() <= nits * 1e-12, "{nits} -> {back}");
        }
    }

    #[test]
    fn srgb_round_trips() {
        for linear in [0.0, 0.001, 0.003_130_8, 0.01, 0.18, 0.5, 1.0] {
            let back = srgb_eotf(srgb_oetf(linear));
            assert!((back - linear).abs() <= 1e-15, "{linear} -> {back}");
        }
    }

    #[test]
    fn non_finite_and_out_of_range_inputs_are_clamped() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(same(pq_eotf(bad), 0.0));
            assert!(same(pq_inverse_eotf(bad), 0.0));
            assert!(same(srgb_oetf(bad), 0.0));
            assert!(same(srgb_eotf(bad), 0.0));
            assert!(same(srgb_inverse_eotf(bad, 200.0, 0.0), 0.0));
            assert!(same(srgb_inverse_eotf(100.0, bad, 0.0), 0.0));
        }
        assert!(same(pq_eotf(2.0), pq_eotf(1.0)));
        assert!(same(pq_inverse_eotf(20_000.0), pq_inverse_eotf(PQ_PEAK_NITS)));
        assert!(same(srgb_inverse_eotf(400.0, 200.0, 0.0), srgb_oetf(1.0)));
        // A black level at or above white is clamped just below white.
        assert!(same(srgb_inverse_eotf(100.0, 200.0, 500.0), 0.0));
    }

    #[test]
    fn clamp_finite_matches_dotnet() {
        assert!(same(clamp_finite(-0.0, 0.0, 1.0, 9.0), -0.0));
        assert!(same(clamp_finite(2.0, 0.0, 1.0, 9.0), 1.0));
        assert!(same(clamp_finite(0.5, 1.0, 0.0, 9.0), 9.0));
        assert!(same(clamp_finite(f64::NAN, 0.0, 1.0, 9.0), 9.0));
        assert!(same(clamp_finite(0.5, f64::NAN, 1.0, 9.0), 0.5));
    }

    #[test]
    fn dotnet_max_is_ieee_maximum() {
        assert!(same(dotnet_max(-0.0, 0.0), 0.0));
        assert!(same(dotnet_max(0.0, -0.0), 0.0));
        assert!(dotnet_max(f64::NAN, 1.0).is_nan());
        assert!(dotnet_max(1.0, f64::NAN).is_nan());
        assert!(same(dotnet_max(1.0, 2.0), 2.0));
        assert!(same(dotnet_max(2.0, 1.0), 2.0));
    }
}
