//! Display events, and what follows once the displays have settled after them.
//!
//! Topology, mode and HDR changes arrive in bursts, so the displays are re-read once the events
//! stop. Until then the heartbeat leaves the displays alone: one may be switching out of HDR, and
//! re-asserting a correction there would put it on an SDR signal. Waking from sleep, unlocking and
//! a display powering back on can also leave a driver's gamma ramp reset while read-back still
//! reports the one written before, so after those every guarded ramp is written again. A display
//! change or a resume may also mean that a program the guard left a display to has gone, so its
//! correction is tried again.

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
    retry_yielded: bool,
}

/// What to do now that the displays have settled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Settled {
    /// Write every guarded ramp again: a driver may have dropped one without read-back showing it.
    pub(super) reassert: bool,
    /// Try the correction again on displays left to another program.
    pub(super) retry_yielded: bool,
}

/// What the display side of one heartbeat does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Beat {
    /// Re-read the displays. Windows sends no message to rely on when the SDR content brightness
    /// slider moves, and the correction depends on that level, so re-reading every beat is how a
    /// new one is followed within a second.
    pub(super) refresh: bool,
    /// Verify guarded ramps and retry releases.
    pub(super) guard: bool,
}

impl Settle {
    /// Notes `event` at `now`. Returns whether to (re)start the [`SETTLE`] timer: yes, unless
    /// events have kept coming for [`SETTLE_MAX`] and the timer already running should fire.
    pub(super) fn note(&mut self, event: DisplayEvent, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        self.reassert |=
            matches!(event, DisplayEvent::Resumed | DisplayEvent::Unlocked | DisplayEvent::DisplayOn);
        self.retry_yielded |= matches!(event, DisplayEvent::Changed | DisplayEvent::Resumed);
        now.saturating_duration_since(since) < SETTLE_MAX
    }

    /// Whether display events are waiting for the displays to settle.
    pub(super) const fn pending(&self) -> bool {
        self.since.is_some()
    }

    /// The settle timer fired: what the events since the last one call for.
    pub(super) fn settled(&mut self) -> Settled {
        let settled = Settled { reassert: self.reassert, retry_yielded: self.retry_yielded };
        *self = Self::default();
        settled
    }

    /// What a heartbeat does with the displays: nothing while display events settle (the settled
    /// refresh is moments away), else re-read them and verify the guarded ramps.
    pub(super) const fn beat(&self) -> Beat {
        let quiet = !self.pending();
        Beat { refresh: quiet, guard: quiet }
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
            assert!(settle.settled().reassert, "{event:?}");
            assert_eq!(settle.settled(), Settled::default(), "{event:?} is handled once");
        }
    }

    #[test]
    fn a_display_change_alone_does_not_reassert() {
        let mut settle = Settle::default();
        settle.note(DisplayEvent::Changed, Instant::now());
        assert!(!settle.settled().reassert);
    }

    #[test]
    fn a_display_change_or_a_resume_tries_yielded_displays_again() {
        let now = Instant::now();
        for (event, retry) in [
            (DisplayEvent::Changed, true),
            (DisplayEvent::Resumed, true),
            (DisplayEvent::Unlocked, false),
            (DisplayEvent::DisplayOn, false),
        ] {
            let mut settle = Settle::default();
            settle.note(event, now);
            assert_eq!(settle.settled().retry_yielded, retry, "{event:?}");
        }
    }

    #[test]
    fn the_heartbeat_leaves_the_displays_alone_while_events_settle() {
        let mut settle = Settle::default();
        settle.note(DisplayEvent::Changed, Instant::now());
        assert_eq!(settle.beat(), Beat { refresh: false, guard: false });
        settle.settled();
        assert_eq!(settle.beat(), Beat { refresh: true, guard: true });
    }

    #[test]
    fn every_quiet_heartbeat_re_reads_the_displays() {
        // So a new SDR white level, which comes with no message to rely on, is followed within a beat.
        let settle = Settle::default();
        assert_eq!(settle.beat(), Beat { refresh: true, guard: true });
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
