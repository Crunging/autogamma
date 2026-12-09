//! Debouncing raw verdicts into a stable mode.
//!
//! - A new owner (alt-tab) applies after a short settle, so switching feels instant.
//! - The same owner changing mode must hold for longer: rides out swapchain re-creation, loading
//!   screens that briefly drop to SDR, and Chromium recreating its swapchain when a video pauses.
//! - `Unknown` maps to a configured mode (no DXGI presenter means GDI or composed desktop content).

use std::time::Duration;

use crate::{MonoTime, PresentationMode};

#[derive(Clone, Copy, Debug)]
pub struct StabilizerConfig {
    pub settle_new_owner: Duration,
    pub hold_same_owner: Duration,
    pub unknown_as: PresentationMode,
}

impl Default for StabilizerConfig {
    fn default() -> Self {
        Self {
            settle_new_owner: Duration::from_millis(250),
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
            _ => {
                self.pending = Some((owner, mode, now));
                now
            }
        };
        if self.stable == Some((owner, mode)) {
            return None;
        }
        if now.saturating_since(since) < self.required_hold(owner) {
            return None;
        }
        self.stable = Some((owner, mode));
        self.stable
    }

    /// When the pending value would be promoted if nothing else changes.
    #[must_use]
    pub fn deadline(&self) -> Option<MonoTime> {
        let (owner, mode, since) = self.pending?;
        (self.stable != Some((owner, mode))).then(|| since + self.required_hold(owner))
    }

    /// Forgets everything, e.g. when the display stops being managed.
    pub fn reset(&mut self) {
        self.stable = None;
        self.pending = None;
    }

    fn required_hold(&self, owner: K) -> Duration {
        match self.stable {
            Some((k, _)) if k == owner => self.cfg.hold_same_owner,
            _ => self.cfg.settle_new_owner,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PresentationMode::{Hdr10, ScRgb, Sdr, Unknown};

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
    fn unknown_counts_as_configured_mode() {
        let mut s = new();
        s.update(3, Unknown, T0);
        assert_eq!(s.update(3, Unknown, at(1.0)), Some((3, Sdr)));
    }
}
