//! Display events, and what follows once the displays have settled after them.
//!
//! Topology, mode and HDR changes arrive in bursts, so the displays are re-read once the events
//! stop. Waking from sleep, unlocking and a display powering back on can also leave a driver's
//! gamma ramp reset while read-back still reports the one written before, so after those every
//! guarded ramp is written again.

use std::time::Duration;

/// How long display events must stop before the displays are re-read.
pub(super) const SETTLE: Duration = Duration::from_millis(500);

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
    pending: bool,
    reassert: bool,
}

/// What to do now that the displays have settled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Settled {
    /// Write every guarded ramp again: a driver may have dropped one without read-back showing it.
    pub(super) reassert: bool,
}

impl Settle {
    /// Notes `event`. The caller (re)arms the [`SETTLE`] timer.
    pub(super) fn note(&mut self, event: DisplayEvent) {
        self.pending = true;
        self.reassert |=
            matches!(event, DisplayEvent::Resumed | DisplayEvent::Unlocked | DisplayEvent::DisplayOn);
    }

    /// The settle timer fired: what the events since the last one call for.
    pub(super) fn settled(&mut self) -> Settled {
        let settled = Settled { reassert: self.reassert };
        *self = Self::default();
        settled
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
        for event in [DisplayEvent::Resumed, DisplayEvent::Unlocked, DisplayEvent::DisplayOn] {
            let mut settle = Settle::default();
            settle.note(DisplayEvent::Changed);
            settle.note(event);
            assert_eq!(settle.settled(), Settled { reassert: true }, "{event:?}");
            assert_eq!(settle.settled(), Settled::default(), "{event:?} is handled once");
        }
    }

    #[test]
    fn a_display_change_alone_does_not_reassert() {
        let mut settle = Settle::default();
        settle.note(DisplayEvent::Changed);
        assert_eq!(settle.settled(), Settled { reassert: false });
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
