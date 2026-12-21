//! Display events, and what follows once the displays have settled after them.
//!
//! Topology, mode and HDR changes arrive in bursts, so the displays are re-read once the events
//! stop. Until then no correction is put back: a display may be switching out of HDR, and
//! re-asserting a correction there would put it on an SDR signal. One that would not come off is
//! still retried. Waking from sleep, unlocking and a display powering back on can also leave a
//! driver's gamma ramp reset while read-back still reports the one written before, so after those
//! every guarded ramp is written again.

use std::time::{Duration, Instant};

/// How long display events must stop before the displays are re-read.
pub(super) const SETTLE: Duration = Duration::from_millis(500);
/// How long a stream of display events may keep postponing the re-read (and with it the guard).
pub(super) const SETTLE_MAX: Duration = Duration::from_secs(2);

/// Something that changes what the displays show or hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayEvent {
    /// `WM_DISPLAYCHANGE` or `WM_SETTINGCHANGE`: topology, mode, HDR or SDR white level.
    Changed,
    /// The system resumed from sleep or hibernation.
    Resumed,
    /// The session was unlocked or connected to.
    Unlocked,
    /// The session's display powered back on.
    DisplayOn,
}

/// Display events waiting for the displays to settle.
#[derive(Debug, Default)]
pub(super) struct Settle {
    /// When the first event still waiting came in.
    since: Option<Instant>,
    reassert: bool,
}

impl Settle {
    /// Notes `event` at `now`. Returns whether to (re)start the [`SETTLE`] timer: yes, unless
    /// events have kept coming for [`SETTLE_MAX`] and the timer already running should fire.
    pub(super) fn note(&mut self, event: DisplayEvent, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        self.reassert |=
            matches!(event, DisplayEvent::Resumed | DisplayEvent::Unlocked | DisplayEvent::DisplayOn);
        now.saturating_duration_since(since) < SETTLE_MAX
    }

    /// Whether display events are waiting for the displays to settle.
    pub(super) const fn pending(&self) -> bool {
        self.since.is_some()
    }

    /// When the first event still waiting came in, if one is.
    pub(super) const fn since(&self) -> Option<Instant> {
        self.since
    }

    /// The settle timer fired. Returns whether the events since the last one call for writing every
    /// guarded ramp again: a driver may have dropped one without read-back showing it.
    pub(super) fn settled(&mut self) -> bool {
        std::mem::take(self).reassert
    }
}

/// The session display's power state, from `GUID_SESSION_DISPLAY_STATUS`.
#[derive(Debug, Default)]
pub(super) struct DisplayPower {
    off: bool,
}

impl DisplayPower {
    /// `GUID_SESSION_DISPLAY_STATUS` data: the display is off.
    pub(super) const OFF: u32 = 0;
    /// `GUID_SESSION_DISPLAY_STATUS` data: the display is on.
    pub(super) const ON: u32 = 1;

    /// Takes a new state (off, on or dimmed). True when the display came back on after being off:
    /// not for the state Windows reports on registering, nor after dimming, which keeps it powered.
    pub(super) fn update(&mut self, state: u32) -> bool {
        match state {
            Self::OFF => {
                self.off = true;
                false
            }
            Self::ON => std::mem::take(&mut self.off),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIMMED: u32 = 2;

    #[test]
    fn a_wake_unlock_or_display_on_reasserts_once_settled() {
        let now = Instant::now();
        for event in [DisplayEvent::Resumed, DisplayEvent::Unlocked, DisplayEvent::DisplayOn] {
            let mut settle = Settle::default();
            settle.note(DisplayEvent::Changed, now);
            settle.note(event, now);
            assert!(settle.settled(), "{event:?}");
            assert!(!settle.settled(), "{event:?} is handled once");
        }
    }

    #[test]
    fn a_display_change_alone_does_not_reassert() {
        let mut settle = Settle::default();
        settle.note(DisplayEvent::Changed, Instant::now());
        assert!(!settle.settled());
    }

    #[test]
    fn events_are_pending_until_the_displays_settle() {
        let mut settle = Settle::default();
        assert!(!settle.pending());
        settle.note(DisplayEvent::Changed, Instant::now());
        assert!(settle.pending());
        settle.settled();
        assert!(!settle.pending());
    }

    #[test]
    fn a_stream_of_events_settles_within_the_cap() {
        let (mut settle, t0) = (Settle::default(), Instant::now());
        assert!(settle.note(DisplayEvent::Changed, t0));
        assert!(settle.note(DisplayEvent::Changed, t0 + SETTLE_MAX / 2));
        assert!(!settle.note(DisplayEvent::Changed, t0 + SETTLE_MAX), "the running timer fires");
        settle.settled();
        assert!(settle.note(DisplayEvent::Changed, t0 + SETTLE_MAX * 2), "a new burst starts over");
    }

    #[test]
    fn the_display_coming_back_on_is_reported_once() {
        let mut power = DisplayPower::default();
        assert!(!power.update(DisplayPower::ON), "the state reported on registering");
        assert!(!power.update(DIMMED));
        assert!(!power.update(DisplayPower::ON), "dimming keeps the display powered");
        assert!(!power.update(DisplayPower::OFF));
        assert!(!power.update(DIMMED));
        assert!(power.update(DisplayPower::ON));
        assert!(!power.update(DisplayPower::ON));
    }
}
