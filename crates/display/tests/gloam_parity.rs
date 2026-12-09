//! Bit-for-bit parity with Gloam.
//!
//! `fixtures/gloam_luts.txt` was dumped by `golden-gen`, which runs Gloam's own C# code (see
//! its README and the format notes in its `Program.cs`). Every comparison here is on IEEE-754
//! bit patterns or exact ramp words, with no tolerance. The port gets there by mirroring
//! Gloam's operations one for one, and on Windows .NET's `Math.Pow` and Rust's `f64::powf` both
//! call the Universal CRT's `pow`. A fixture regenerated on a machine where the UCRT picks a
//! different `pow` code path could in principle differ in the last bit.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use autogamma_display::lut::{
    GammaRamp, GammaTarget, LUT_SIZE, RAMP_SIZE, hdr_correction_lut, sanitize_sdr_white, transfer,
};

const FIXTURE: &str = include_str!("fixtures/gloam_luts.txt");

/// The fixture's records of one kind, split into fields (without the kind).
fn records(kind: &'static str) -> impl Iterator<Item = Vec<&'static str>> {
    FIXTURE.lines().filter(|line| !line.is_empty() && !line.starts_with('#')).filter_map(move |line| {
        let mut fields = line.split(' ');
        (fields.next() == Some(kind)).then(|| fields.collect())
    })
}

fn f64_from_bits(hex: &str) -> f64 {
    f64::from_bits(u64::from_str_radix(hex, 16).unwrap_or_else(|_| panic!("bad f64 bits {hex:?}")))
}

fn words(hex: &[&str]) -> Vec<u16> {
    hex.iter()
        .map(|word| u16::from_str_radix(word, 16).unwrap_or_else(|_| panic!("bad word {word:?}")))
        .collect()
}

fn target(name: &str) -> GammaTarget {
    match name {
        "gamma22" => GammaTarget::Gamma22,
        "gamma24" => GammaTarget::Gamma24,
        other => panic!("unknown gamma target {other:?}"),
    }
}

fn envelope(mode: &str) -> bool {
    match mode {
        "envelope" => true,
        "raw" => false,
        other => panic!("unknown envelope mode {other:?}"),
    }
}

fn flag(field: &str) -> bool {
    match field {
        "1" => true,
        "0" => false,
        other => panic!("bad flag {other:?}"),
    }
}

/// Asserts that a ramp built here matches Gloam's words on every channel, and that Gloam's
/// "the envelope clamped something" flag agrees with this port's envelope check.
fn assert_ramp(label: &str, lut: &[f64], envelope: bool, gloam_clamped: bool, gloam: &[u16]) {
    let ours = GammaRamp::from_lut(lut, envelope);
    for (name, channel) in ["red", "green", "blue"].into_iter().zip(ours.channels()) {
        assert_eq!(channel.as_slice(), gloam, "{label}: {name} channel differs from Gloam");
    }
    let clamped = envelope && !GammaRamp::from_lut(lut, false).fits_gdi_envelope();
    assert_eq!(clamped, gloam_clamped, "{label}: envelope clamping disagrees with Gloam");
}

#[test]
fn transfer_functions_match_bit_for_bit() {
    let mut failures = String::new();
    let mut checked = 0;
    for fields in records("tf") {
        let (function, expected) = (fields[0], f64_from_bits(fields[1]));
        let args: Vec<f64> = fields[2..].iter().map(|hex| f64_from_bits(hex)).collect();
        let actual = match (function, args.as_slice()) {
            ("pq_eotf", &[x]) => transfer::pq_eotf(x),
            ("pq_inverse_eotf", &[x]) => transfer::pq_inverse_eotf(x),
            ("srgb_oetf", &[x]) => transfer::srgb_oetf(x),
            ("srgb_eotf", &[x]) => transfer::srgb_eotf(x),
            ("srgb_inverse_eotf", &[nits, white, black]) => transfer::srgb_inverse_eotf(nits, white, black),
            ("sanitize_sdr_white", &[x]) => sanitize_sdr_white(x),
            _ => panic!("unknown transfer function record {fields:?}"),
        };
        if actual.to_bits() != expected.to_bits() {
            writeln!(failures, "{function}{args:?}: ours {actual:e}, Gloam {expected:e}").unwrap();
        }
        checked += 1;
    }
    assert!(checked > 2000, "only {checked} transfer-function records");
    assert!(failures.is_empty(), "transfer functions differ from Gloam:\n{failures}");
}

#[test]
fn hdr_luts_match_bit_for_bit() {
    let mut checked = 0;
    for fields in records("lut") {
        let (target, white) = (target(fields[0]), fields[1].parse::<f64>().unwrap());
        let gloam: Vec<f64> = fields[2..].iter().map(|hex| f64_from_bits(hex)).collect();
        assert_eq!(gloam.len(), LUT_SIZE);

        let ours = hdr_correction_lut(target, white);
        let mismatches: Vec<_> = (0..LUT_SIZE).filter(|&i| ours[i].to_bits() != gloam[i].to_bits()).collect();
        assert!(
            mismatches.is_empty(),
            "{target} @ {white} nits: {} entries differ from Gloam, first at {}: ours {:e}, Gloam {:e} ({} ulp)",
            mismatches.len(),
            mismatches[0],
            ours[mismatches[0]],
            gloam[mismatches[0]],
            ours[mismatches[0]].to_bits().abs_diff(gloam[mismatches[0]].to_bits()),
        );
        checked += 1;
    }
    assert_eq!(checked, 24);
}

#[test]
fn hdr_ramps_match_exactly() {
    let mut checked = 0;
    for fields in records("ramp") {
        let (target, white) = (target(fields[0]), fields[1].parse::<f64>().unwrap());
        let (envelope, clamped, gloam) = (envelope(fields[2]), flag(fields[3]), words(&fields[4..]));
        assert_eq!(gloam.len(), RAMP_SIZE);

        // End to end: this port's LUT through this port's ramp builder.
        let label = format!("{target} @ {white} nits ({})", fields[2]);
        assert_ramp(&label, &hdr_correction_lut(target, white), envelope, clamped, &gloam);
        assert_eq!(GammaRamp::hdr_correction(target, white, envelope).red.as_slice(), gloam, "{label}");
        checked += 1;
    }
    assert_eq!(checked, 48);
}

#[test]
fn synthetic_curves_build_identical_ramps() {
    let curves: HashMap<&str, Vec<f64>> = records("curve")
        .map(|fields| (fields[0], fields[1..].iter().map(|hex| f64_from_bits(hex)).collect()))
        .collect();

    let mut checked = 0;
    let mut any_clamped = false;
    for fields in records("curve_ramp") {
        let lut = curves.get(fields[0]).unwrap_or_else(|| panic!("no curve {:?}", fields[0]));
        let (envelope, clamped) = (envelope(fields[1]), flag(fields[2]));
        assert_ramp(
            &format!("curve {} ({})", fields[0], fields[1]),
            lut,
            envelope,
            clamped,
            &words(&fields[3..]),
        );
        any_clamped |= clamped;
        checked += 1;
    }
    assert_eq!(checked, 2 * curves.len());
    assert!(any_clamped, "the synthetic curves must exercise the envelope clamp");
}

#[test]
fn fixture_covers_the_full_grid() {
    let whites: BTreeSet<u64> =
        records("lut").map(|fields| fields[1].parse::<f64>().unwrap().to_bits()).collect();
    let expected: BTreeSet<u64> =
        [40.0, 80.0, 100.0, 160.0, 200.0, 203.0, 240.0, 280.0, 300.0, 400.0, 480.0, 1000.0]
            .into_iter()
            .map(f64::to_bits)
            .collect();
    assert_eq!(whites, expected);
    for target in ["gamma22", "gamma24"] {
        assert_eq!(records("lut").filter(|fields| fields[0] == target).count(), expected.len(), "{target}");
    }
    assert!(FIXTURE.starts_with("# Golden values from Gloam"), "fixture header missing");
}
