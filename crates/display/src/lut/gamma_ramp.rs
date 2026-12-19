//! The 256-entry, 16-bit hardware gamma ramp, and Gloam's way of building one from a LUT.

use std::fmt;
use std::ops::RangeInclusive;

use super::transfer::{clamp_finite, pq_eotf, pq_inverse_eotf};
use super::{GammaTarget, MAX_SDR_WHITE_NITS, MIN_SDR_WHITE_NITS, hdr_correction_lut};

/// Entries per channel in a GDI hardware gamma ramp.
pub const RAMP_SIZE: usize = 256;

/// How far, in 16-bit counts, a read-back ramp entry may stray from the ramp that was written
/// before it counts as overwritten (Gloam's `RampToleranceCounts`, about 0.8% of full scale).
/// Drivers quantize ramps (10-bit hardware, for instance). An external overwrite such as an
/// identity reset or another app's night mode deviates far more than this.
pub const RAMP_MATCH_TOLERANCE: u16 = 512;

/// Without the `GdiIcmGammaRange` registry unlock, Windows rejects any `SetDeviceGammaRamp`
/// call in which some entry's high byte is more than this far from the entry's index.
pub const GDI_ENVELOPE_HALF_RANGE: u8 = 128;

/// How many SDR white levels [`GammaRamp::is_hdr_correction`] tries, evenly spaced in PQ signal
/// from [`MIN_SDR_WHITE_NITS`] to [`MAX_SDR_WHITE_NITS`] (about 0.004 apart). Corrections change
/// smoothly with the white level, and at this spacing one for any level in between is within
/// 70 counts of a correction tried.
const WHITE_GRID_POINTS: u16 = 85;

/// The least a ramp must differ from identity, in 16-bit counts, to count as part of a correction
/// ([`GammaRamp::shows_in_part`]): one step of a 10-bit ramp. Less than that is what a driver's
/// rounding leaves of identity, and at most 3% of a correction: nothing anyone would see.
const FAINTEST_PART: u16 = 64;

/// A display's hardware gamma ramp: for each channel, the 16-bit output for each of 256 evenly
/// spaced input levels.
///
/// The layout is `#[repr(C)]` and identical to GDI's `WORD[3][256]` ramp buffer, so a ramp can
/// be passed to `GetDeviceGammaRamp`/`SetDeviceGammaRamp` as is.
///
/// `Debug` prints every 32nd entry (and the last) of each channel, not all 768 words.
#[derive(Clone, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct GammaRamp {
    /// Red channel.
    pub red: [u16; RAMP_SIZE],
    /// Green channel.
    pub green: [u16; RAMP_SIZE],
    /// Blue channel.
    pub blue: [u16; RAMP_SIZE],
}

const _: () = assert!(size_of::<GammaRamp>() == 3 * RAMP_SIZE * size_of::<u16>());

impl GammaRamp {
    /// The pass-through ramp: entry `i` is `i * 257`, spanning `0..=65535` in even steps.
    pub const IDENTITY: Self = Self::uniform(identity_channel());

    /// A ramp that applies the same curve to all three channels.
    #[must_use]
    pub const fn uniform(channel: [u16; RAMP_SIZE]) -> Self {
        Self { red: channel, green: channel, blue: channel }
    }

    /// Resamples a LUT of normalized values (any length of at least 2) onto the ramp, on all
    /// three channels. This is Gloam's `BuildRampChannel`, which matches what Argyll's
    /// `dispwin` does when it loads a 1024-point `.cal`:
    ///
    /// 1. Interpolates linearly between the two nearest LUT entries.
    /// 2. Clamps to `[0, 1]` and maps non-finite values to 0.
    /// 3. Scales to `0..=65535`, rounding half to even like .NET's `Math.Round`.
    /// 4. If `envelope` is set, clamps each entry into [`gdi_envelope`]. Windows would
    ///    otherwise reject the whole ramp, and applying the closest accepted ramp beats
    ///    applying nothing. Pass `!gamma_range_unlocked()` (from the `ramp` module).
    ///
    /// # Panics
    ///
    /// If `lut` has fewer than 2 entries.
    #[must_use]
    pub fn from_lut(lut: &[f64], envelope: bool) -> Self {
        Self::uniform(ramp_channel(lut, envelope))
    }

    /// The ramp for [`hdr_correction_lut`]`(target, sdr_white_nits)`, built with
    /// [`GammaRamp::from_lut`].
    #[must_use]
    pub fn hdr_correction(target: GammaTarget, sdr_white_nits: f64, envelope: bool) -> Self {
        Self::from_lut(&hdr_correction_lut(target, sdr_white_nits), envelope)
    }

    /// Whether this is, within `tolerance` counts, a ramp [`GammaRamp::hdr_correction`] builds for
    /// either target at any SDR white level Windows allows, with or without the envelope: a
    /// correction of ours, even one an earlier run wrote at a white level since changed. Pass
    /// [`RAMP_MATCH_TOLERANCE`]: white levels are tried on a grid, which uses up to 70 counts of
    /// it, and a correction is thousands of counts from identity or a calibration curve.
    ///
    /// This builds up to 170 corrections (about 20 ms), so it is for a one-off check, not for
    /// every read-back.
    #[must_use]
    pub fn is_hdr_correction(&self, tolerance: u16) -> bool {
        white_grid().any(|white| {
            [GammaTarget::Gamma22, GammaTarget::Gamma24].into_iter().any(|target| {
                let lut = hdr_correction_lut(target, white);
                [false, true]
                    .into_iter()
                    .any(|envelope| Self::from_lut(&lut, envelope).matches(self, tolerance))
            })
        })
    }

    /// Whether `shown` is this ramp part of the way through a fade from or to identity: what a
    /// fade writes at each step, and what a fade that is cut short leaves on the display.
    ///
    /// The [`blend`](Self::blend) of identity and this ramp that fits `shown` best must be at
    /// least [`FAINTEST_PART`] from identity, and `shown` within `tolerance` counts of it and
    /// within a quarter of its depth. A quarter, because a shallow blend is within a fixed
    /// tolerance of identity itself: `shown` only counts as part of this ramp if this ramp's shape
    /// accounts for most of what sets it apart from identity. That keeps identity as a driver
    /// rounds it from being taken for a step. The price is that a step read back through a driver
    /// that rounds is only told from identity once it is about four times as deep as the rounding.
    ///
    /// This is for the one correction a display is known to have been fading, and cheap enough
    /// for every read-back. It does not tell corrections from other ramps in general, as
    /// [`is_hdr_correction`](Self::is_hdr_correction) does for whole ones: many a smooth curve
    /// that darkens only the shadows is within a quarter of some part of a correction.
    #[must_use]
    pub fn shows_in_part(&self, shown: &Self, tolerance: u16) -> bool {
        // How much of this ramp fits `shown` best: least squares over every entry, with both
        // measured from identity.
        let (mut along, mut length) = (0.0, 0.0);
        for (whole, shown) in self.channels().into_iter().zip(shown.channels()) {
            for ((&whole, &shown), &identity) in whole.iter().zip(shown).zip(&Self::IDENTITY.red) {
                let whole = f64::from(identity) - f64::from(whole);
                along += whole * (f64::from(identity) - f64::from(shown));
                length += whole * whole;
            }
        }
        if length <= 0.0 {
            return false;
        }
        let part = Self::IDENTITY.blend(self, along / length);
        let depth = part.max_abs_diff(&Self::IDENTITY);
        depth >= FAINTEST_PART && part.matches(shown, tolerance.min(depth / 4))
    }

    /// The red, green and blue channels, in that order.
    #[must_use]
    pub const fn channels(&self) -> [&[u16; RAMP_SIZE]; 3] {
        [&self.red, &self.green, &self.blue]
    }

    /// Whether this is exactly [`GammaRamp::IDENTITY`].
    #[must_use]
    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    /// Whether Windows would accept this ramp without the `GdiIcmGammaRange` unlock: every
    /// entry lies within [`gdi_envelope`] of its index.
    #[must_use]
    pub fn fits_gdi_envelope(&self) -> bool {
        self.channels().iter().all(|channel| {
            channel.iter().zip(0..=u8::MAX).all(|(word, index)| gdi_envelope(index).contains(word))
        })
    }

    /// The largest difference between corresponding entries of two ramps, over all channels.
    #[must_use]
    pub fn max_abs_diff(&self, other: &Self) -> u16 {
        self.channels()
            .into_iter()
            .zip(other.channels())
            .flat_map(|(ours, theirs)| ours.iter().zip(theirs))
            .map(|(ours, theirs)| ours.abs_diff(*theirs))
            .max()
            .unwrap_or(0)
    }

    /// Whether every entry of `other` is within `tolerance` counts of this ramp, like Gloam's
    /// read-back check (which uses [`RAMP_MATCH_TOLERANCE`]).
    #[must_use]
    pub fn matches(&self, other: &Self, tolerance: u16) -> bool {
        self.max_abs_diff(other) <= tolerance
    }

    /// The ramp `weight` of the way from this one to `other`, entry by entry: this ramp at 0,
    /// `other` at 1. A weight outside that range is taken as the nearer end, and one that is not a
    /// number as 0. Every entry lies between the two ramps' entries, so a blend of two ramps
    /// Windows accepts is one it accepts.
    #[must_use]
    pub fn blend(&self, other: &Self, weight: f64) -> Self {
        let weight = clamp_finite(weight, 0.0, 1.0, 0.0);
        Self {
            red: blend_channel(&self.red, &other.red, weight),
            green: blend_channel(&self.green, &other.green, weight),
            blue: blend_channel(&self.blue, &other.blue, weight),
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rounded, and between two u16 values"
)]
fn blend_channel(from: &[u16; RAMP_SIZE], to: &[u16; RAMP_SIZE], weight: f64) -> [u16; RAMP_SIZE] {
    std::array::from_fn(|index| {
        let (from, to) = (f64::from(from[index]), f64::from(to[index]));
        (from + (to - from) * weight).round() as u16
    })
}

impl Default for GammaRamp {
    /// The identity ramp.
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl fmt::Debug for GammaRamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        /// Every 32nd entry plus the last: enough to see the curve's shape in a log line.
        struct Samples<'a>(&'a [u16; RAMP_SIZE]);

        impl fmt::Debug for Samples<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list().entries(self.0.iter().step_by(32).chain(self.0.last())).finish()
            }
        }

        if self.is_identity() {
            f.write_str("GammaRamp::IDENTITY")
        } else if self.red == self.green && self.green == self.blue {
            f.debug_tuple("GammaRamp::uniform").field(&Samples(&self.red)).finish()
        } else {
            f.debug_struct("GammaRamp")
                .field("red", &Samples(&self.red))
                .field("green", &Samples(&self.green))
                .field("blue", &Samples(&self.blue))
                .finish()
        }
    }
}

/// The values Windows accepts at ramp entry `index` unless `GdiIcmGammaRange` is unlocked: the
/// entry's high byte must be within [`GDI_ENVELOPE_HALF_RANGE`] of `index`. Monotonicity is not
/// required. One entry outside its range makes Windows reject the whole ramp.
#[must_use]
pub fn gdi_envelope(index: u8) -> RangeInclusive<u16> {
    let lowest_high_byte = index.saturating_sub(GDI_ENVELOPE_HALF_RANGE);
    let lower = u16::from(lowest_high_byte) * 256;
    // One past the highest accepted high byte, times 256, minus one: the end of that byte's run.
    // It overflows to "no limit" once the highest accepted high byte is 0xFF.
    let past_highest = u16::from(index) + u16::from(GDI_ENVELOPE_HALF_RANGE) + 1;
    let upper = past_highest.checked_mul(256).map_or(u16::MAX, |end| end - 1);
    lower..=upper
}

/// The SDR white levels [`GammaRamp::is_hdr_correction`] tries, in nits, lowest first.
fn white_grid() -> impl Iterator<Item = f64> {
    let (lowest, highest) = (pq_inverse_eotf(MIN_SDR_WHITE_NITS), pq_inverse_eotf(MAX_SDR_WHITE_NITS));
    let last = f64::from(WHITE_GRID_POINTS - 1);
    (0..WHITE_GRID_POINTS).map(move |point| pq_eotf(lowest + (highest - lowest) * f64::from(point) / last))
}

const fn identity_channel() -> [u16; RAMP_SIZE] {
    let mut channel = [0; RAMP_SIZE];
    let mut index: u16 = 0;
    while index < 256 {
        channel[index as usize] = index * 257;
        index += 1;
    }
    channel
}

/// Gloam's `NativeGammaRamp.BuildRampChannel`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "Gloam's (int) and (double) casts: `pos` lies in [0, lut.len() - 1], so truncating it \
              is a floor that fits usize, and LUT lengths are far below 2^52"
)]
fn ramp_channel(lut: &[f64], envelope: bool) -> [u16; RAMP_SIZE] {
    assert!(lut.len() >= 2, "a LUT needs at least 2 entries to be resampled, got {}", lut.len());
    let last = lut.len() - 1;

    let mut channel = [0; RAMP_SIZE];
    for (word, index) in channel.iter_mut().zip(0..=u8::MAX) {
        let pos = f64::from(index) / 255.0 * last as f64;
        let lo = pos as usize;
        let hi = (lo + 1).min(last);
        let frac = pos - lo as f64;
        let value = lut[lo] + (lut[hi] - lut[lo]) * frac;

        let quantized = quantize(clamp_finite(value, 0.0, 1.0, 0.0));
        *word = if envelope {
            let accepted = gdi_envelope(index);
            quantized.clamp(*accepted.start(), *accepted.end())
        } else {
            quantized
        };
    }
    channel
}

/// Gloam's `(ushort)Math.Clamp(Math.Round(value * 65535.0), 0, 65535)`. `Math.Round(double)`
/// rounds half to even, which differs from [`f64::round`].
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to [0, 65535] first, and already integral"
)]
fn quantize(unit: f64) -> u16 {
    (unit * 65535.0).round_ties_even().clamp(0.0, 65535.0) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear_lut(len: u16) -> Vec<f64> {
        (0..len).map(|i| f64::from(i) / f64::from(len - 1)).collect()
    }

    #[test]
    fn a_blend_runs_from_one_ramp_to_the_other_and_stays_between_them() {
        let (identity, correction) =
            (GammaRamp::IDENTITY, GammaRamp::hdr_correction(GammaTarget::Gamma22, 200.0, true));
        assert_eq!(identity.blend(&correction, 0.0), identity);
        assert_eq!(identity.blend(&correction, 1.0), correction);
        assert_eq!(identity.blend(&correction, -3.0), identity);
        assert_eq!(identity.blend(&correction, 7.0), correction);
        assert_eq!(identity.blend(&correction, f64::NAN), identity);

        let half = identity.blend(&correction, 0.5);
        for ((from, to), mixed) in identity.green.iter().zip(&correction.green).zip(&half.green) {
            assert!((*from.min(to)..=*from.max(to)).contains(mixed));
            assert!(mixed.abs_diff(*from).abs_diff(mixed.abs_diff(*to)) <= 1, "half way, to rounding");
        }
        assert!(half.fits_gdi_envelope(), "a blend of two ramps Windows accepts is one it accepts");
        assert!(half.max_abs_diff(&identity) < correction.max_abs_diff(&identity));
    }

    #[test]
    fn identity_spans_full_scale_in_even_steps() {
        let identity = GammaRamp::IDENTITY;
        for (index, &word) in (0_u16..).zip(&identity.red) {
            assert_eq!(word, index * 257);
        }
        assert_eq!(identity.red[255], u16::MAX);
        assert!(identity.is_identity());
        assert_eq!(GammaRamp::default(), identity);
        assert!(identity.fits_gdi_envelope());
    }

    #[test]
    fn linear_luts_resample_to_identity() {
        for len in [2, 17, 256, 1024, 4096] {
            assert!(GammaRamp::from_lut(&linear_lut(len), true).is_identity(), "length {len}");
        }
    }

    #[test]
    fn quantize_rounds_half_to_even() {
        for (scaled, expected) in [(2.5, 2), (3.5, 4), (65534.5, 65534), (0.4999, 0)] {
            let unit = scaled / 65535.0;
            // Only meaningful when the scaling round-trips exactly onto the tie.
            assert_eq!((unit * 65535.0_f64).to_bits(), f64::to_bits(scaled), "{scaled} is not a tie");
            assert_eq!(quantize(unit), expected, "{scaled}");
        }
    }

    #[test]
    fn envelope_bounds() {
        assert_eq!(gdi_envelope(0), 0..=33023);
        assert_eq!(gdi_envelope(126), 0..=65279);
        assert_eq!(gdi_envelope(127), 0..=u16::MAX);
        assert_eq!(gdi_envelope(128), 0..=u16::MAX);
        assert_eq!(gdi_envelope(129), 256..=u16::MAX);
        assert_eq!(gdi_envelope(255), 32512..=u16::MAX);
    }

    #[test]
    fn envelope_clamps_only_when_asked() {
        let black = [0.0; 1024];
        let raw = GammaRamp::from_lut(&black, false);
        assert!(raw.red.iter().all(|&w| w == 0));
        assert!(!raw.fits_gdi_envelope());

        let bounded = GammaRamp::from_lut(&black, true);
        assert!(bounded.fits_gdi_envelope());
        assert_eq!(bounded.red[128], 0);
        assert_eq!(bounded.red[129], 256);
        assert_eq!(bounded.red[255], 32512);
    }

    #[test]
    fn non_finite_and_out_of_range_entries() {
        let lut = [f64::NAN, f64::INFINITY, -1.0, 2.0];
        let ramp = GammaRamp::from_lut(&lut, false);
        assert_eq!(ramp.red[0], 0, "NaN maps to 0");
        assert_eq!(ramp.red[255], u16::MAX, "2.0 clamps to full scale");
    }

    #[test]
    fn hdr_corrections_need_no_envelope() {
        for target in [GammaTarget::Gamma22, GammaTarget::Gamma24] {
            for white in [40.0, 80.0, 203.0, 480.0, 1000.0] {
                let raw = GammaRamp::hdr_correction(target, white, false);
                assert!(raw.fits_gdi_envelope(), "{target} @ {white}");
                assert_eq!(raw, GammaRamp::hdr_correction(target, white, true));
            }
        }
    }

    #[test]
    fn white_grid_spans_every_white_level_windows_allows() {
        let whites: Vec<f64> = white_grid().collect();
        assert!((whites[0] - MIN_SDR_WHITE_NITS).abs() < 1e-6, "{}", whites[0]);
        assert!((whites[whites.len() - 1] - MAX_SDR_WHITE_NITS).abs() < 1e-6, "{}", whites[whites.len() - 1]);
        assert!(whites.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn a_correction_between_two_grid_whites_is_close_to_one_of_them() {
        let whites: Vec<f64> = white_grid().collect();
        for target in [GammaTarget::Gamma22, GammaTarget::Gamma24] {
            let mut worst = 0;
            for pair in whites.windows(2) {
                let between = pq_eotf(f64::midpoint(pq_inverse_eotf(pair[0]), pq_inverse_eotf(pair[1])));
                let ramp = GammaRamp::hdr_correction(target, between, false);
                let nearest = pair
                    .iter()
                    .map(|&white| ramp.max_abs_diff(&GammaRamp::hdr_correction(target, white, false)))
                    .min()
                    .unwrap_or(u16::MAX);
                worst = worst.max(nearest);
            }
            assert!(worst <= 70, "{target}: {worst} counts between grid points");
        }
    }

    #[test]
    fn recognizes_our_corrections_at_any_white_level() {
        for target in [GammaTarget::Gamma22, GammaTarget::Gamma24] {
            for white in [MIN_SDR_WHITE_NITS, 97.3, 203.0, 311.7, 642.9, MAX_SDR_WHITE_NITS] {
                for envelope in [false, true] {
                    let ramp = GammaRamp::hdr_correction(target, white, envelope);
                    assert!(ramp.is_hdr_correction(RAMP_MATCH_TOLERANCE), "{target} @ {white}, {envelope}");
                }
            }
        }
        // Read back through a driver that keeps 10 bits per entry.
        let mut quantized = GammaRamp::hdr_correction(GammaTarget::Gamma24, 158.4, true);
        for word in quantized.red.iter_mut().chain(&mut quantized.green).chain(&mut quantized.blue) {
            *word &= !0x3f;
        }
        assert!(quantized.is_hdr_correction(RAMP_MATCH_TOLERANCE));
    }

    #[test]
    fn does_not_take_other_ramps_for_ours() {
        let calibration = GammaRamp::from_lut(&[0.02, 0.95], false);
        let night_light = GammaRamp {
            blue: GammaRamp::from_lut(&[0.0, 0.6], false).blue,
            ..GammaRamp::hdr_correction(GammaTarget::Gamma22, 203.0, false)
        };
        for ramp in [GammaRamp::IDENTITY, calibration, night_light] {
            assert!(!ramp.is_hdr_correction(RAMP_MATCH_TOLERANCE), "{ramp:?}");
        }
    }

    /// A 1024-point LUT of `curve` over `0..=1`.
    fn unit_lut(curve: impl Fn(f64) -> f64) -> Vec<f64> {
        (0..1024_u16).map(|i| curve(f64::from(i) / 1023.0)).collect()
    }

    /// What a driver that keeps `bits` bits per entry reads `ramp` back as, cutting the rest off
    /// or (`round`) rounding to the nearest.
    fn kept_bits(mut ramp: GammaRamp, bits: u32, round: bool) -> GammaRamp {
        let step = 1_u32 << (16 - bits);
        for word in ramp.red.iter_mut().chain(&mut ramp.green).chain(&mut ramp.blue) {
            let kept = (u32::from(*word) + if round { step / 2 } else { 0 }) / step * step;
            *word = u16::try_from(kept).unwrap_or(u16::MAX - (u16::MAX % u16::try_from(step).unwrap_or(1)));
        }
        ramp
    }

    /// A correction for each target at white levels on and off the grid.
    fn corrections() -> impl Iterator<Item = GammaRamp> {
        [GammaTarget::Gamma22, GammaTarget::Gamma24].into_iter().flat_map(|target| {
            [MIN_SDR_WHITE_NITS, 97.3, 200.0, 311.7, MAX_SDR_WHITE_NITS]
                .into_iter()
                .map(move |white| GammaRamp::hdr_correction(target, white, true))
        })
    }

    #[test]
    fn a_step_of_a_fade_shows_its_correction_in_part() {
        // Read back as written, and through drivers that keep 10 and 8 bits per entry, cutting
        // the rest off or rounding: a step is told from identity once it is four times as deep as
        // what the driver drops.
        let drivers = [(16, FAINTEST_PART), (10, 4 * 64), (8, 4 * 256)];
        for whole in corrections() {
            for step in 1..=100 {
                let part = GammaRamp::IDENTITY.blend(&whole, f64::from(step) / 100.0);
                let depth = part.max_abs_diff(&GammaRamp::IDENTITY);
                for (bits, deep_enough) in drivers {
                    for round in [false, true] {
                        let read = kept_bits(part.clone(), bits, round);
                        assert!(
                            depth < deep_enough || whole.shows_in_part(&read, RAMP_MATCH_TOLERANCE),
                            "step {step} of 100, {depth} counts deep, at {bits} bits, rounded: {round}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn identity_is_no_part_of_a_correction_however_a_driver_rounds_it() {
        for whole in corrections() {
            for bits in [8, 9, 10, 12, 16] {
                for round in [false, true] {
                    let read = kept_bits(GammaRamp::IDENTITY, bits, round);
                    assert!(!whole.shows_in_part(&read, RAMP_MATCH_TOLERANCE), "{bits} bits, {round}");
                }
            }
            // Nor is the last trace of a fade: under one step of a 10-bit ramp.
            let trace = GammaRamp::IDENTITY.blend(&whole, 0.005);
            assert!(trace.max_abs_diff(&GammaRamp::IDENTITY) < FAINTEST_PART);
            assert!(!whole.shows_in_part(&trace, RAMP_MATCH_TOLERANCE));
        }
    }

    #[test]
    fn a_curve_of_another_shape_is_no_part_of_a_correction() {
        // One curve on every channel, as a correction is, but not its shape: a gamma adjustment, a
        // dimmer, and shadows lifted where a correction lowers them. And a night light, which
        // lowers green and blue only.
        let gamma = GammaRamp::from_lut(&unit_lut(|x| x.powf(1.1)), false);
        let dimmer = GammaRamp::from_lut(&[0.0, 0.9], false);
        let lifted = GammaRamp::from_lut(&unit_lut(|x| x + 0.02 * (1.0 - x)), false);
        let night_light = GammaRamp {
            green: GammaRamp::from_lut(&[0.0, 0.8], false).green,
            blue: GammaRamp::from_lut(&[0.0, 0.6], false).blue,
            ..GammaRamp::IDENTITY
        };
        for whole in corrections() {
            for other in [&gamma, &dimmer, &lifted, &night_light] {
                assert!(!whole.shows_in_part(other, RAMP_MATCH_TOLERANCE), "{other:?}");
            }
        }
    }

    #[test]
    fn matching_uses_an_inclusive_tolerance() {
        let identity = GammaRamp::IDENTITY;
        let mut drifted = identity.clone();
        drifted.blue[10] += RAMP_MATCH_TOLERANCE;
        assert_eq!(identity.max_abs_diff(&drifted), RAMP_MATCH_TOLERANCE);
        assert!(identity.matches(&drifted, RAMP_MATCH_TOLERANCE));
        drifted.blue[10] += 1;
        assert!(!identity.matches(&drifted, RAMP_MATCH_TOLERANCE));
        assert!(!drifted.matches(&identity, RAMP_MATCH_TOLERANCE));
    }

    #[test]
    #[should_panic(expected = "at least 2 entries")]
    fn rejects_single_entry_luts() {
        let _ = GammaRamp::from_lut(&[0.5], false);
    }

    #[test]
    fn debug_is_compact() {
        assert_eq!(format!("{:?}", GammaRamp::IDENTITY), "GammaRamp::IDENTITY");
        let dark = GammaRamp::from_lut(&[0.0, 0.5], false);
        let shown = format!("{dark:?}");
        assert!(shown.starts_with("GammaRamp::uniform([0, "), "{shown}");
        assert!(shown.len() < 120, "{shown}");
    }
}
