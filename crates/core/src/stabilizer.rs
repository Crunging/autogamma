//! Debouncing raw verdicts into a stable mode.
//!
//! - A new owner (alt-tab) applies after a short settle, so switching feels instant.
//! - The same owner starting native HDR (a video starting to play, a game turning HDR on) applies
//!   almost as fast: until it does, the correction darkens the HDR picture.
//! - So does a browser page turning HDR from SDR: browser HDR is HDR video, left uncorrected like native
//!   HDR, and until the change applies the correction sits on top of it. The wait runs on across native
//!   HDR in any encoding and browser HDR, so an owner that changes encoding on the way in (HDR10 to
//!   scRGB), or a page whose video moves between the browser's surface and its own, does not start it
//!   over.
//! - So does an app turning Auto HDR, or a page turning wide color, from SDR. Both are corrected by
//!   default, so entering them changes nothing on screen then (leaving them for HDR video is a change of
//!   kind, which waits the full hold); it keeps the `auto_hdr = "off"` and `wide_color = "off"` escape
//!   hatches as quick as HDR.
//! - Any other change by the same owner must hold for longer: rides out swapchain re-creation, loading
//!   screens that briefly drop to SDR, and Chromium rebuilding a video's swapchain on play, seek or a
//!   player resize (0.3 to 0.8 s of SDR in recordings).
//! - `Unknown` counts as SDR (no DXGI presenter means GDI or composed desktop content).

use std::time::Duration;

use crate::{MonoTime, PresentationMode};

/// A different owner's mode applies after this.
const SETTLE_NEW_OWNER: Duration = Duration::from_millis(250);
/// The same owner moving into native HDR from any other mode, or from a mode that is not HDR into browser
/// HDR, Auto HDR or wide color, applies after this. Between other kinds of HDR it is a change of kind,
/// which waits the full same-owner hold.
const ENTER_HDR: Duration = Duration::from_millis(500);
/// Any other change by the same owner applies after this.
const HOLD_SAME_OWNER: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Default)]
pub struct Stabilizer<K> {
    stable: Option<(K, PresentationMode)>,
    pending: Option<(K, PresentationMode, MonoTime)>,
}

impl<K: Copy + Eq> Stabilizer<K> {
    #[must_use]
    pub const fn new() -> Self {
        Self { stable: None, pending: None }
    }

    /// The current stable owner and mode.
    #[must_use]
    pub const fn stable(&self) -> Option<(K, PresentationMode)> {
        self.stable
    }

    /// Feeds the raw verdict for the current owner. Returns the new stable value when it changes.
    pub fn update(
        &mut self,
        owner: K,
        raw: PresentationMode,
        now: MonoTime,
    ) -> Option<(K, PresentationMode)> {
        let mode = if raw == PresentationMode::Unknown { PresentationMode::Sdr } else { raw };
        let since = match self.pending {
            Some((k, m, since)) if k == owner && m == mode => since,
            // Still on the way into HDR content, in another encoding or on another surface: both leave
            // the correction off, so the wait runs on. Once it is stable, such a change is any other.
            Some((k, m, since))
                if k == owner
                    && shows_hdr_content(m)
                    && shows_hdr_content(mode)
                    && self.stable.is_none_or(|(who, was)| who != owner || !shows_hdr_content(was)) =>
            {
                self.pending = Some((owner, mode, since));
                since
            }
            _ => {
                self.pending = Some((owner, mode, now));
                now
            }
        };
        if self.stable == Some((owner, mode)) {
            return None;
        }
        if now.saturating_since(since) < self.required_hold(owner, mode) {
            return None;
        }
        self.stable = Some((owner, mode));
        self.stable
    }

    /// When the pending value would be promoted if nothing else changes.
    #[must_use]
    pub fn deadline(&self) -> Option<MonoTime> {
        let (owner, mode, since) = self.pending?;
        (self.stable != Some((owner, mode))).then(|| since + self.required_hold(owner, mode))
    }

    fn required_hold(&self, owner: K, mode: PresentationMode) -> Duration {
        match self.stable {
            Some((k, stable)) if k == owner => {
                let entering = if mode.is_native_hdr() {
                    !stable.is_native_hdr()
                } else {
                    matches!(
                        mode,
                        PresentationMode::BrowserHdr
                            | PresentationMode::AutoHdr
                            | PresentationMode::WideColor
                    ) && !stable.is_hdr()
                };
                if entering { ENTER_HDR } else { HOLD_SAME_OWNER }
            }
            _ => SETTLE_NEW_OWNER,
        }
    }
}

/// HDR the app shows itself, native or a page's HDR video: left uncorrected by default either way.
/// Not Auto HDR, which is SDR content that Windows converts (and corrected by default).
const fn shows_hdr_content(mode: PresentationMode) -> bool {
    mode.is_native_hdr() || matches!(mode, PresentationMode::BrowserHdr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PresentationMode::{AutoHdr, BrowserHdr, Hdr10, ScRgb, Sdr, Unknown, WideColor};

    const T0: MonoTime = MonoTime::from_ticks(1_000_000_000);

    fn at(secs: f64) -> MonoTime {
        T0 + Duration::from_secs_f64(secs)
    }

    fn new() -> Stabilizer<u32> {
        Stabilizer::new()
    }

    #[test]
    fn new_owner_applies_after_short_settle() {
        let mut s = new();
        s.update(1, Sdr, T0);
        s.update(1, Sdr, at(1.0));
        assert_eq!(s.update(2, Hdr10, at(2.0)), None);
        assert_eq!(s.deadline(), Some(at(2.25)));
        assert_eq!(s.update(2, Hdr10, at(2.3)), Some((2, Hdr10)));
        assert_eq!(s.deadline(), None);
    }

    #[test]
    fn same_owner_blip_is_ignored() {
        let mut s = new();
        s.update(2, ScRgb, T0);
        s.update(2, ScRgb, at(1.0));
        assert_eq!(s.stable(), Some((2, ScRgb)));
        // Chromium recreates its swapchain: SDR for ~1.4 s, then scRGB again.
        for (mode, t) in [(Sdr, 2.0), (Sdr, 3.4), (ScRgb, 3.6), (ScRgb, 6.0)] {
            assert_eq!(s.update(2, mode, at(t)), None);
        }
        assert_eq!(s.stable(), Some((2, ScRgb)));
    }

    #[test]
    fn same_owner_sustained_change_applies() {
        let mut s = new();
        s.update(2, Hdr10, T0);
        s.update(2, Hdr10, at(1.0));
        s.update(2, Sdr, at(2.0));
        assert_eq!(s.stable(), Some((2, Hdr10)));
        assert_eq!(s.update(2, Sdr, at(4.1)), Some((2, Sdr)));
    }

    #[test]
    fn starting_hdr_applies_sooner_than_leaving_it() {
        for hdr in [Hdr10, BrowserHdr, AutoHdr, WideColor] {
            let mut s = new();
            s.update(2, Sdr, T0);
            s.update(2, Sdr, at(1.0));
            assert_eq!(s.update(2, hdr, at(2.0)), None);
            assert_eq!(s.deadline(), Some(at(2.5)), "{hdr}");
            assert_eq!(s.update(2, hdr, at(2.5)), Some((2, hdr)));
            assert_eq!(s.update(2, Sdr, at(3.0)), None);
            assert_eq!(s.deadline(), Some(at(5.0)), "{hdr}");
            assert_eq!(s.update(2, Sdr, at(4.9)), None);
            assert_eq!(s.update(2, Sdr, at(5.0)), Some((2, Sdr)));
        }
    }

    #[test]
    fn a_shorter_hdr_blip_is_ignored() {
        for hdr in [Hdr10, BrowserHdr, AutoHdr, WideColor] {
            let mut s = new();
            s.update(2, Sdr, T0);
            s.update(2, Sdr, at(1.0));
            assert_eq!(s.update(2, hdr, at(2.0)), None);
            assert_eq!(s.deadline(), Some(at(2.5)), "{hdr}");
            assert_eq!(s.update(2, hdr, at(2.4)), None);
            assert_eq!(s.update(2, Sdr, at(2.45)), None);
            assert_eq!(s.deadline(), None, "{hdr}");
            assert_eq!(s.update(2, Sdr, at(5.0)), None);
            assert_eq!(s.stable(), Some((2, Sdr)), "{hdr}");
        }
    }

    #[test]
    fn video_swapchain_rebuilds_do_not_reach_the_display() {
        // SDR gaps measured while Brave rebuilt an RTX Video HDR swapchain (play, seek, theater mode).
        let mut s = new();
        s.update(2, Hdr10, T0);
        s.update(2, Hdr10, at(1.0));
        let mut t = 2.0;
        for gap in [0.26, 0.31, 0.38, 0.65, 0.79] {
            assert_eq!(s.update(2, Sdr, at(t)), None);
            assert_eq!(s.update(2, Sdr, at(t + gap - 0.01)), None);
            assert_eq!(s.update(2, Hdr10, at(t + gap)), None);
            t += gap + 5.0;
        }
        assert_eq!(s.stable(), Some((2, Hdr10)));
    }

    #[test]
    fn hdr_video_starting_on_a_wide_color_page_applies_as_soon_as_on_an_sdr_one() {
        for from in [Sdr, WideColor] {
            let mut s = new();
            s.update(2, from, T0);
            s.update(2, from, at(1.0));
            assert_eq!(s.update(2, BrowserHdr, at(2.0)), None);
            assert_eq!(s.deadline(), Some(at(2.5)), "from {from}");
            assert_eq!(s.update(2, BrowserHdr, at(2.5)), Some((2, BrowserHdr)));
        }
    }

    #[test]
    fn a_page_turning_wide_color_applies_like_browser_hdr_and_leaving_it_holds() {
        let mut s = new();
        s.update(2, Sdr, T0);
        s.update(2, Sdr, at(1.0));
        assert_eq!(s.update(2, WideColor, at(2.0)), None);
        assert_eq!(s.deadline(), Some(at(2.5)));
        assert_eq!(s.update(2, WideColor, at(2.5)), Some((2, WideColor)));
        // A chat app's screenshot scrolled out of view for a second, then back: no change.
        assert_eq!(s.update(2, Sdr, at(3.0)), None);
        assert_eq!(s.deadline(), Some(at(5.0)));
        assert_eq!(s.update(2, WideColor, at(4.0)), None);
        assert_eq!(s.stable(), Some((2, WideColor)));
    }

    #[test]
    fn hdr_video_ending_for_a_wide_color_page_waits_the_full_hold() {
        let mut s = new();
        s.update(2, BrowserHdr, T0);
        s.update(2, BrowserHdr, at(1.0));
        assert_eq!(s.update(2, WideColor, at(2.0)), None);
        assert_eq!(s.deadline(), Some(at(4.0)));
        // A blip of wide color (the root recreated a little late) never reaches the display.
        assert_eq!(s.update(2, BrowserHdr, at(3.0)), None);
        assert_eq!(s.stable(), Some((2, BrowserHdr)));
    }

    #[test]
    fn moving_between_kinds_of_hdr_waits_the_full_hold() {
        for (from, to) in [(ScRgb, Hdr10), (Hdr10, BrowserHdr), (AutoHdr, BrowserHdr), (Hdr10, WideColor)] {
            let mut s = new();
            s.update(2, from, T0);
            s.update(2, from, at(1.0));
            assert_eq!(s.update(2, to, at(2.0)), None);
            assert_eq!(s.deadline(), Some(at(4.0)), "{from} to {to}");
        }
        // Nor does the wait run on across encodings or surfaces once HDR content is stable.
        for (from, a, b, due) in [
            (BrowserHdr, Hdr10, ScRgb, 2.8),
            (ScRgb, BrowserHdr, Hdr10, 4.3),
            (Hdr10, ScRgb, BrowserHdr, 4.3),
        ] {
            let mut s = new();
            s.update(2, from, T0);
            s.update(2, from, at(1.0));
            assert_eq!(s.update(2, a, at(2.0)), None);
            assert_eq!(s.update(2, b, at(2.3)), None);
            assert_eq!(s.deadline(), Some(at(due)), "{from}: {a} then {b}");
        }
    }

    #[test]
    fn native_entry_across_encodings_counts_only_continuous_native_time() {
        let mut s = new();
        s.update(1, Sdr, T0);
        s.update(1, Sdr, at(1.));
        assert_eq!(s.update(1, Hdr10, at(2.)), None);
        assert_eq!(s.update(1, ScRgb, at(2.4)), None);
        assert_eq!(s.deadline(), Some(at(2.5)));
        assert_eq!(s.update(1, ScRgb, at(2.5)), Some((1, ScRgb)));
        s.update(1, Hdr10, at(3.));
        assert_eq!(s.deadline(), Some(at(5.)));
        assert_eq!(s.update(1, ScRgb, at(3.4)), None);
        assert_eq!(s.deadline(), None);
    }

    /// A page's HDR video moves between the browser's surface (browser HDR) and its own (HDR10) on the
    /// way in, as Chromium promotes it to an overlay or takes it back.
    #[test]
    fn hdr_video_moving_between_surfaces_on_the_way_in_counts_as_one_run() {
        for from in [Sdr, WideColor] {
            for (a, b) in [(BrowserHdr, Hdr10), (Hdr10, BrowserHdr)] {
                let mut s = new();
                s.update(2, from, T0);
                s.update(2, from, at(1.0));
                assert_eq!(s.update(2, a, at(2.0)), None);
                assert_eq!(s.update(2, b, at(2.2)), None);
                assert_eq!(s.deadline(), Some(at(2.5)), "{from}: {a} then {b}");
                assert_eq!(s.update(2, a, at(2.4)), None);
                assert_eq!(s.update(2, b, at(2.49)), None);
                assert_eq!(s.update(2, b, at(2.5)), Some((2, b)), "{from}: {a} then {b}");
            }
        }
    }

    #[test]
    fn another_owner_or_other_evidence_breaks_the_hdr_run() {
        for gap in [AutoHdr, WideColor, Sdr, Unknown] {
            let mut s = new();
            s.update(1, Sdr, T0);
            s.update(1, Sdr, at(1.));
            s.update(1, Hdr10, at(2.));
            s.update(1, gap, at(2.3));
            s.update(1, ScRgb, at(2.4));
            assert_eq!(s.deadline(), Some(at(2.9)));
            assert_eq!(s.update(1, ScRgb, at(2.5)), None);
            assert_eq!(s.update(2, Hdr10, at(2.6)), None);
            assert_eq!(s.deadline(), Some(at(2.85)));
        }
        // Browser HDR in between does not break it.
        let mut s = new();
        s.update(1, Sdr, T0);
        s.update(1, Sdr, at(1.));
        s.update(1, Hdr10, at(2.));
        s.update(1, BrowserHdr, at(2.3));
        s.update(1, ScRgb, at(2.4));
        assert_eq!(s.deadline(), Some(at(2.5)));
    }

    #[test]
    fn unknown_counts_as_sdr() {
        let mut s = new();
        s.update(3, Unknown, T0);
        assert_eq!(s.update(3, Unknown, at(1.0)), Some((3, Sdr)));
    }
}
