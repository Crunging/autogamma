//! Debouncing raw verdicts into a stable mode.
//!
//! - A new owner (alt-tab) applies after a short settle, so switching feels instant.
//! - The same owner starting native HDR (a video starting to play, a game turning HDR on) applies
//!   almost as fast: until it does, the correction darkens the HDR picture. The wait is for native HDR
//!   in any encoding, so an owner that changes encoding on the way in (HDR10 to scRGB) does not start it
//!   over.
//! - So does a browser page turning HDR from SDR: browser HDR is left uncorrected by default, and until
//!   the change applies the correction sits on top of the HDR page. A page turning wide color does too,
//!   which changes nothing by default (both are corrected) and keeps the `wide_color = "off"` escape
//!   hatch as quick as browser HDR always was.
//! - Any other change by the same owner must hold for longer: rides out swapchain re-creation, loading
//!   screens that briefly drop to SDR, and Chromium rebuilding a video's swapchain on play, seek or a
//!   player resize (0.3 to 0.8 s of SDR in recordings).
//! - `Unknown` maps to a configured mode (no DXGI presenter means GDI or composed desktop content).

use std::time::Duration;

use crate::{MonoTime, PresentationMode};

#[derive(Clone, Copy, Debug)]
pub struct StabilizerConfig {
    /// A different owner's mode applies after this.
    pub settle_new_owner: Duration,
    /// The same owner moving into native HDR applies after this, counted across its HDR encodings.
    pub enter_native_hdr: Duration,
    /// The same owner moving from a non-HDR mode into browser HDR, or into wide color from SDR, applies
    /// after this. From any kind of HDR it is a change of kind, which waits the full same-owner hold.
    pub enter_browser_hdr: Duration,
    /// Any other change by the same owner applies after this.
    pub hold_same_owner: Duration,
    pub unknown_as: PresentationMode,
}

impl Default for StabilizerConfig {
    fn default() -> Self {
        Self {
            settle_new_owner: Duration::from_millis(250),
            enter_native_hdr: Duration::from_millis(500),
            enter_browser_hdr: Duration::from_millis(500),
            hold_same_owner: Duration::from_secs(2),
            unknown_as: PresentationMode::Sdr,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Stabilizer<K> {
    cfg: StabilizerConfig,
    stable: Option<(K, PresentationMode)>,
    pending: Option<(K, PresentationMode, MonoTime)>,
}

impl<K: Copy + Eq> Stabilizer<K> {
    #[must_use]
    pub const fn new(cfg: StabilizerConfig) -> Self {
        Self { cfg, stable: None, pending: None }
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
        let mode = if raw == PresentationMode::Unknown { self.cfg.unknown_as } else { raw };
        let since = match self.pending {
            Some((k, m, since)) if k == owner && m == mode => since,
            // Still on the way into native HDR, in another encoding: both leave the correction off, so
            // the wait runs on. Once native HDR is stable, a change of encoding is any other change.
            Some((k, m, since))
                if k == owner
                    && m.is_native_hdr()
                    && mode.is_native_hdr()
                    && self.stable.is_none_or(|(who, was)| who != owner || !was.is_native_hdr()) =>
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

    /// Forgets everything, e.g. when the display stops being managed.
    pub fn reset(&mut self) {
        self.stable = None;
        self.pending = None;
    }

    fn required_hold(&self, owner: K, mode: PresentationMode) -> Duration {
        match self.stable {
            Some((k, stable)) if k == owner => {
                if mode.is_native_hdr() && !stable.is_native_hdr() {
                    self.cfg.enter_native_hdr
                } else if matches!(mode, PresentationMode::BrowserHdr | PresentationMode::WideColor)
                    && !stable.is_hdr()
                {
                    self.cfg.enter_browser_hdr
                } else {
                    self.cfg.hold_same_owner
                }
            }
            _ => self.cfg.settle_new_owner,
        }
    }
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
        Stabilizer::new(StabilizerConfig::default())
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
    fn starting_native_hdr_applies_sooner_than_leaving_it() {
        let mut s = new();
        s.update(2, Sdr, T0);
        s.update(2, Sdr, at(1.0));
        assert_eq!(s.update(2, Hdr10, at(2.0)), None);
        assert_eq!(s.deadline(), Some(at(2.5)));
        assert_eq!(s.update(2, Hdr10, at(2.5)), Some((2, Hdr10)));
        assert_eq!(s.update(2, Sdr, at(3.0)), None);
        assert_eq!(s.deadline(), Some(at(5.0)));
        assert_eq!(s.update(2, Sdr, at(4.9)), None);
        assert_eq!(s.update(2, Sdr, at(5.0)), Some((2, Sdr)));
    }

    #[test]
    fn a_shorter_hdr_blip_is_ignored() {
        let mut s = new();
        s.update(2, Sdr, T0);
        s.update(2, Sdr, at(1.0));
        assert_eq!(s.update(2, Hdr10, at(2.0)), None);
        assert_eq!(s.update(2, Hdr10, at(2.4)), None);
        assert_eq!(s.update(2, Sdr, at(2.45)), None);
        assert_eq!(s.update(2, Sdr, at(5.0)), None);
        assert_eq!(s.stable(), Some((2, Sdr)));
    }

    #[test]
    fn a_page_turning_browser_hdr_applies_sooner_than_leaving_it() {
        let mut s = new();
        s.update(2, Sdr, T0);
        s.update(2, Sdr, at(1.0));
        assert_eq!(s.update(2, BrowserHdr, at(2.0)), None);
        assert_eq!(s.deadline(), Some(at(2.5)));
        assert_eq!(s.update(2, BrowserHdr, at(2.5)), Some((2, BrowserHdr)));
        assert_eq!(s.update(2, Sdr, at(3.0)), None);
        assert_eq!(s.deadline(), Some(at(5.0)));
        assert_eq!(s.update(2, Sdr, at(4.9)), None);
        assert_eq!(s.update(2, Sdr, at(5.0)), Some((2, Sdr)));
    }

    #[test]
    fn a_shorter_browser_hdr_blip_is_ignored() {
        let mut s = new();
        s.update(2, Sdr, T0);
        s.update(2, Sdr, at(1.0));
        assert_eq!(s.update(2, BrowserHdr, at(2.0)), None);
        assert_eq!(s.deadline(), Some(at(2.5)));
        assert_eq!(s.update(2, BrowserHdr, at(2.4)), None);
        assert_eq!(s.update(2, Sdr, at(2.45)), None);
        assert_eq!(s.deadline(), None);
        assert_eq!(s.update(2, Sdr, at(5.0)), None);
        assert_eq!(s.stable(), Some((2, Sdr)));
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

    #[test]
    fn another_owner_or_non_native_evidence_breaks_the_native_run() {
        for gap in [AutoHdr, BrowserHdr, Sdr, Unknown] {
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
    }

    #[test]
    fn unknown_counts_as_configured_mode() {
        let mut s = new();
        s.update(3, Unknown, T0);
        assert_eq!(s.update(3, Unknown, at(1.0)), Some((3, Sdr)));
    }
}
