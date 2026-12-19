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
    let numerator = (n - C1).max(0.0);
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
    fn non_finite_and_out_of_range_inputs_are_clamped() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(same(pq_eotf(bad), 0.0));
            assert!(same(pq_inverse_eotf(bad), 0.0));
            assert!(same(srgb_oetf(bad), 0.0));
        }
        assert!(same(pq_eotf(2.0), pq_eotf(1.0)));
        assert!(same(pq_inverse_eotf(20_000.0), pq_inverse_eotf(PQ_PEAK_NITS)));
        assert!(same(srgb_oetf(2.0), srgb_oetf(1.0)));
    }

    #[test]
    fn clamp_finite_matches_dotnet() {
        assert!(same(clamp_finite(-0.0, 0.0, 1.0, 9.0), -0.0));
        assert!(same(clamp_finite(2.0, 0.0, 1.0, 9.0), 1.0));
        assert!(same(clamp_finite(0.5, 1.0, 0.0, 9.0), 9.0));
        assert!(same(clamp_finite(f64::NAN, 0.0, 1.0, 9.0), 9.0));
        assert!(same(clamp_finite(0.5, f64::NAN, 1.0, 9.0), 0.5));
    }
}
