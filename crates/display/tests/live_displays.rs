//! Read-only checks against the real display configuration. Ignored by default because the
//! output depends on the machine. Run with:
//!
//! ```text
//! cargo test -p autogamma-display --test live_displays -- --ignored --nocapture
//! ```
//!
//! Nothing here writes a gamma ramp.

use autogamma_display::lut::{GammaTarget, RAMP_MATCH_TOLERANCE};
use autogamma_display::{GammaRamp, active_displays, display_for_monitor, gamma_range_unlocked, read_ramp};

#[test]
#[ignore = "reads this machine's display configuration; run with --ignored --nocapture"]
fn enumerate_and_read_back() {
    let displays = active_displays().expect("enumerate displays");
    assert!(!displays.is_empty(), "no active displays");
    println!("GdiIcmGammaRange unlocked: {}", gamma_range_unlocked());

    for display in &displays {
        println!(
            "{} {:?}\n  id: {}\n  hmonitor: {:#x}, rect: {:?} ({}x{})\n  hdr: {}, SDR white: {} nits",
            display.gdi_name,
            display.friendly_name,
            display.id,
            display.hmonitor,
            display.rect,
            display.rect.width(),
            display.rect.height(),
            display.hdr,
            display.sdr_white_nits,
        );
        assert_ne!(display.hmonitor, 0, "{}: no desktop monitor", display.gdi_name);
        assert_eq!(
            display_for_monitor(&displays, display.hmonitor).map(|d| &d.gdi_name),
            Some(&display.gdi_name)
        );

        match read_ramp(&display.gdi_name) {
            Ok(ramp) => {
                let correction =
                    GammaRamp::hdr_correction(GammaTarget::Gamma22, display.sdr_white_nits, true);
                println!(
                    "  ramp: {ramp:?}\n  identity: {}, matches gamma 2.2 correction: {} (max deviation {})",
                    ramp.is_identity(),
                    ramp.matches(&correction, RAMP_MATCH_TOLERANCE),
                    ramp.max_abs_diff(&correction),
                );
            }
            Err(error) => println!("  ramp: unreadable ({error})"),
        }
    }
}
