//! Checking the displays closely for a moment after something happened.
//!
//! Two things the correction depends on change without a word from Windows. It resets a display's
//! gamma ramp to identity on most display events, some tenths of a second to over a second after
//! them. And a new SDR white level can be read only some milliseconds after the notice that it
//! changed. Neither comes out of nowhere, though: nearly every one follows something the tray does
//! hear of (a window coming to the front, the displays settling, a monitor's settings changing). So
//! after each of those the displays are checked every [`CLOSE`] for [`SPAN`], instead of once a
//! heartbeat: a reset ramp is back within a few frames, not up to a second later.
//!
//! A check that had to put a ramp back makes the next ones wait twice as long. Something that keeps
//! replacing the ramp then meets a correction that gives ground to the heartbeat's pace within
//! [`SPAN`], rather than one written twenty times a second.

use std::time::{Duration, Instant};

/// How long between checks while watching closely. A check reads each corrected display's ramp
/// back, about half a millisecond a display.
pub(super) const CLOSE: Duration = Duration::from_millis(50);
/// How long after the last thing that happened the close checks go on. Windows has reset the ramp
/// up to 1.2 s after the SDR white level changed.
pub(super) const SPAN: Duration = Duration::from_secs(2);

/// Whether the displays are being checked closely, and how closely.
#[derive(Debug, Default)]
pub(super) struct Watch {
    /// When the close checks end. `None`: not watching.
    until: Option<Instant>,
    /// The wait before the next check.
    wait: Duration,
}

impl Watch {
    /// Something happened at `now` that a ramp reset or a new white level may follow. Returns the
    /// wait to start the timer with, or `None` when checks are already running every [`CLOSE`]:
    /// restarting the timer on every one of a stream of events would keep it from ever firing.
    pub(super) fn start(&mut self, now: Instant) -> Option<Duration> {
        let running = self.active(now) && self.wait == CLOSE;
        self.until = Some(now + SPAN);
        self.wait = CLOSE;
        (!running).then_some(CLOSE)
    }

    /// A check ran at `now`. `restored`: it had to put a ramp back. Returns the wait before the
    /// next check, or `None` when the watch is over and the heartbeat's checks are enough.
    pub(super) fn checked(&mut self, now: Instant, restored: bool) -> Option<Duration> {
        let until = self.until?;
        if restored {
            self.wait *= 2;
        }
        if now + self.wait > until {
            self.until = None;
            return None;
        }
        Some(self.wait)
    }

    /// Whether close checks are running at `now`, so the heartbeat can leave the displays to them.
    /// By the clock, not by a flag alone: should a check ever fail to come, the watch still ends
    /// when its span is over, and the heartbeat and the next event take over.
    pub(super) fn active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now <= until)
    }

    /// Ends the watch: whatever stopped it starts another when the displays can be checked again.
    pub(super) fn stop(&mut self) {
        self.until = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs checks until the watch ends, a ramp put back at each check listed in `restored` (counted
    /// from 1). Returns when each check ran, from the start.
    fn checks(watch: &mut Watch, t0: Instant, restored: &[usize]) -> Vec<Duration> {
        let mut at = t0 + watch.start(t0).expect("starts the timer");
        let mut ran = Vec::new();
        loop {
            ran.push(at - t0);
            match watch.checked(at, restored.contains(&ran.len())) {
                Some(wait) => at += wait,
                None => return ran,
            }
        }
    }

    #[test]
    fn checks_every_close_interval_for_the_span() {
        let mut watch = Watch::default();
        let ran = checks(&mut watch, Instant::now(), &[]);
        assert_eq!(ran.first(), Some(&CLOSE));
        assert_eq!(ran.last(), Some(&SPAN));
        assert_eq!(ran.len(), usize::try_from(SPAN.as_millis() / CLOSE.as_millis()).unwrap());
        assert_eq!(watch.checked(Instant::now(), false), None, "over until something else happens");
    }

    #[test]
    fn each_ramp_put_back_doubles_the_wait() {
        let mut watch = Watch::default();
        let ran = checks(&mut watch, Instant::now(), &[1, 2, 3, 4, 5, 6]);
        let ms: Vec<u128> = ran.iter().map(Duration::as_millis).collect();
        assert_eq!(ms, [50, 150, 350, 750, 1550], "50 ms, then 100, 200, 400 and 800 ms later");
    }

    #[test]
    fn one_reset_is_followed_at_half_the_pace() {
        let mut watch = Watch::default();
        let ran = checks(&mut watch, Instant::now(), &[3]);
        assert_eq!(ran[..4], [50, 100, 150, 250].map(Duration::from_millis));
        assert_eq!(ran.last(), Some(&Duration::from_millis(1950)));
    }

    #[test]
    fn something_else_happening_extends_the_watch_without_restarting_the_timer() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        assert_eq!(watch.start(t0), Some(CLOSE));
        let later = t0 + Duration::from_millis(30);
        assert_eq!(watch.start(later), None, "the running timer fires as planned");
        assert_eq!(watch.checked(later + SPAN, false), None, "and the span counts from the later event");
        assert_eq!(watch.start(later + SPAN), Some(CLOSE), "over: the next event starts the timer again");
    }

    #[test]
    fn something_else_happening_brings_slowed_checks_back_to_close() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        watch.start(t0);
        assert_eq!(watch.checked(t0 + CLOSE, true), Some(CLOSE * 2));
        assert_eq!(watch.start(t0 + CLOSE), Some(CLOSE), "the timer is running at the slower pace");
    }

    #[test]
    fn a_watch_whose_checks_never_came_is_over_after_its_span() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        assert!(!watch.active(t0));
        watch.start(t0);
        assert!(watch.active(t0 + SPAN));
        let late = t0 + SPAN + CLOSE;
        assert!(!watch.active(late), "the heartbeat checks the displays again");
        assert_eq!(watch.start(late), Some(CLOSE), "and the next event starts the timer again");
    }

    #[test]
    fn a_stopped_watch_checks_no_more() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        watch.start(t0);
        watch.stop();
        assert_eq!(watch.checked(t0 + CLOSE, false), None);
        assert_eq!(watch.start(t0 + CLOSE), Some(CLOSE));
    }
}
