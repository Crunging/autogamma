//! When to give up on a missing service.
//!
//! Without the service nothing tells the tray what is on screen. A restart or an update takes seconds
//! and keeps the current correction; a longer outage hands the displays back to Windows until the
//! service returns, since a correction held blind would also land on HDR games started meanwhile.

use std::time::{Duration, Instant};

/// How long the service may be unreachable before the displays go back to Windows' own gamma.
pub(super) const GRACE: Duration = Duration::from_secs(30);

/// Tracks one outage of the service link at a time.
#[derive(Debug, Default)]
pub(super) struct Outage {
    since: Option<Instant>,
    released: bool,
}

impl Outage {
    /// The link is synced again: any outage is over.
    pub(super) fn end(&mut self) {
        *self = Self::default();
    }

    /// The link is down at `now`. True exactly once per outage, when it has lasted `grace`.
    pub(super) fn should_release(&mut self, now: Instant, grace: Duration) -> bool {
        let since = *self.since.get_or_insert(now);
        if self.released || now.saturating_duration_since(since) < grace {
            return false;
        }
        self.released = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_gap_keeps_the_correction() {
        let (mut outage, t0) = (Outage::default(), Instant::now());
        assert!(!outage.should_release(t0, GRACE));
        assert!(!outage.should_release(t0 + GRACE / 2, GRACE));
        outage.end();
        // The clock restarted with the reconnect.
        assert!(!outage.should_release(t0 + GRACE, GRACE));
    }

    #[test]
    fn a_long_outage_releases_once_and_again_after_reconnecting() {
        let (mut outage, t0) = (Outage::default(), Instant::now());
        assert!(!outage.should_release(t0, GRACE));
        assert!(outage.should_release(t0 + GRACE, GRACE));
        assert!(!outage.should_release(t0 + GRACE * 3, GRACE));
        outage.end();
        assert!(!outage.should_release(t0 + GRACE * 5, GRACE));
        assert!(outage.should_release(t0 + GRACE * 6, GRACE));
    }
}
