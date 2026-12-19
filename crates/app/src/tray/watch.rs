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
//! These checks read the ramps back, not the displays, unless a monitor's settings changed (below).
//! After a window comes to the front or the displays settle, the displays themselves are left to the
//! heartbeat and to the display events Windows sends.
//!
//! A check that had to put a ramp back makes the next ones wait twice as long, up to [`SLOWEST`], and
//! a window coming to the front meanwhile does not undo that. Something that keeps replacing the ramp then meets a
//! correction that gives ground to the heartbeat's pace, rather than one written twenty times a
//! second for as long as windows come and go.
//!
//! A notice that a monitor's settings changed is different in three ways. The white level it may bring
//! is worth following at once, so the checks go back to every [`CLOSE`], and for [`SPAN`] after the
//! notice they read the displays as well as the ramps (see [`Watch::scans`]). And the same notice comes
//! when HDR is switched off, before the display says so: a ramp found reset in that moment belongs to
//! the switch, and putting the correction back would put it on an SDR signal. So after such a notice
//! no ramp is put back until the notice has turned out to be a new white level, or [`QUIET`] has
//! passed.

use std::time::{Duration, Instant};

/// How long between checks while watching closely. A check reads each corrected display's ramp
/// back, about half a millisecond a display.
pub(super) const CLOSE: Duration = Duration::from_millis(50);
/// How long after the last thing that happened the close checks go on. Windows has reset the ramp
/// up to 1.2 s after the SDR white level changed.
pub(super) const SPAN: Duration = Duration::from_secs(2);
/// The longest wait between checks, however often a ramp had to be put back: the heartbeat's pace,
/// because the heartbeat leaves the ramps to these checks for as long as they run.
pub(super) const SLOWEST: Duration = Duration::from_secs(1);
/// How long after a notice that a monitor's settings changed no ramp is put back, unless a new white
/// level explains the notice first. When HDR was switched off, the display went on reporting HDR for
/// 0.32 s after the notice (measured once), so this leaves room. The slider does not wait it out:
/// its new level shows within some hundredths of a second.
pub(super) const QUIET: Duration = Duration::from_secs(1);

/// Whether the displays are being checked closely, and how closely.
#[derive(Debug, Default)]
pub(super) struct Watch {
    /// When the close checks end. `None`: not watching.
    until: Option<Instant>,
    /// The wait before the next check.
    wait: Duration,
    /// Until when a ramp found replaced is left as it is.
    quiet_until: Option<Instant>,
    /// Until when the checks read the displays too: [`SPAN`] after a monitor's settings last changed.
    scan_until: Option<Instant>,
}

impl Watch {
    /// Something happened at `now` that a ramp reset may follow. Returns the wait to start the timer
    /// with, or `None` when checks are already running: they go on for another [`SPAN`] at the pace
    /// they have, slowed or not.
    pub(super) fn start(&mut self, now: Instant) -> Option<Duration> {
        let running = self.active(now);
        self.until = Some(now + SPAN);
        if running {
            return None;
        }
        self.wait = CLOSE;
        Some(CLOSE)
    }

    /// A monitor's settings changed at `now`: a new white level may follow at once, and a ramp reset
    /// later. Returns the wait to start the timer over with, or `None` when checks are already
    /// running every [`CLOSE`]: restarting the timer on every one of a stream of notices would keep
    /// it from ever firing.
    pub(super) fn follow(&mut self, now: Instant) -> Option<Duration> {
        let running = self.active(now) && self.wait == CLOSE;
        self.until = Some(now + SPAN);
        self.wait = CLOSE;
        self.quiet_until = Some(now + QUIET);
        self.scan_until = Some(now + SPAN);
        (!running).then_some(CLOSE)
    }

    /// Whether a check at `now` reads the displays as well as the ramps: only within [`SPAN`] of a
    /// notice that a monitor's settings changed, when a new white level may show at any check, or a
    /// display be on its way out of HDR before Windows says so. A watch that follows a window coming
    /// to the front or the displays settling only puts back ramps Windows reset, so the heartbeat keeps
    /// reading the displays meanwhile.
    pub(super) fn scans(&self, now: Instant) -> bool {
        self.active(now) && self.scan_until.is_some_and(|until| now <= until)
    }

    /// The notice was about a white level, which has been followed: no display is switching modes,
    /// and a ramp found replaced from here on is one to put back.
    pub(super) fn level_followed(&mut self) {
        self.quiet_until = None;
    }

    /// Whether a ramp found replaced may be put back at `now`: not just after a monitor's settings
    /// changed, while that may still be a display leaving HDR.
    pub(super) fn may_restore(&self, now: Instant) -> bool {
        self.quiet_until.is_none_or(|until| now >= until)
    }

    /// A check ran at `now`. `restored`: it had to put a ramp back. Returns the wait before the
    /// next check, or `None` when the watch is over and the heartbeat's checks are enough.
    pub(super) fn checked(&mut self, now: Instant, restored: bool) -> Option<Duration> {
        let until = self.until?;
        if restored {
            self.wait = (self.wait * 2).min(SLOWEST);
        }
        if now + self.wait > until {
            self.until = None;
            return None;
        }
        Some(self.wait)
    }

    /// Whether close checks are running at `now`, so the heartbeat can leave the ramps to them.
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
        assert!(watch.active(later + SPAN), "the span counts from the later event");
        assert_eq!(
            watch.checked(later + Duration::from_millis(1950), false),
            Some(CLOSE),
            "so a check this late has a next"
        );
        assert_eq!(watch.checked(later + SPAN, false), None);
        assert_eq!(watch.start(later + SPAN), Some(CLOSE), "over: the next event starts the timer again");
    }

    #[test]
    fn a_window_coming_to_the_front_leaves_slowed_checks_slowed() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        watch.start(t0);
        assert_eq!(watch.checked(t0 + CLOSE, true), Some(CLOSE * 2));
        assert_eq!(watch.start(t0 + CLOSE), None, "the timer runs on at the slower pace");
        assert_eq!(watch.checked(t0 + CLOSE * 3, false), Some(CLOSE * 2));
        assert!(watch.active(t0 + CLOSE + SPAN), "for the longer span all the same");
    }

    #[test]
    fn a_monitor_notice_brings_slowed_checks_back_to_close() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        watch.start(t0);
        assert_eq!(watch.checked(t0 + CLOSE, true), Some(CLOSE * 2));
        assert_eq!(watch.follow(t0 + CLOSE), Some(CLOSE), "the timer is running at the slower pace");
        assert_eq!(watch.checked(t0 + CLOSE * 2, false), Some(CLOSE));
    }

    #[test]
    fn a_stream_of_monitor_notices_does_not_restart_the_timer() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        assert_eq!(watch.follow(t0), Some(CLOSE));
        for ms in [5, 10, 15, 45] {
            assert_eq!(watch.follow(t0 + Duration::from_millis(ms)), None, "{ms} ms");
        }
        assert_eq!(watch.checked(t0 + CLOSE, false), Some(CLOSE));
    }

    #[test]
    fn no_ramp_is_put_back_just_after_a_monitor_notice() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        assert!(watch.may_restore(t0));
        watch.start(t0);
        assert!(watch.may_restore(t0), "a window coming to the front holds nothing back");
        watch.follow(t0);
        assert!(!watch.may_restore(t0));
        assert!(!watch.may_restore(t0 + Duration::from_millis(999)));
        assert!(watch.may_restore(t0 + QUIET));
        // Each notice counts: while the slider is dragged, nothing is put back.
        watch.follow(t0 + QUIET);
        assert!(!watch.may_restore(t0 + QUIET + CLOSE));
        // Nor by the heartbeat, should the watch have been stopped meanwhile.
        watch.stop();
        assert!(!watch.may_restore(t0 + QUIET + CLOSE));
        assert!(watch.may_restore(t0 + QUIET * 2));
    }

    #[test]
    fn a_slowed_watch_never_checks_less_often_than_the_heartbeat() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        watch.start(t0);
        let mut at = t0 + CLOSE;
        // A ramp put back at each of the first four checks: by 1.55 s the wait is 0.8 s.
        for _ in 0..4 {
            at += watch.checked(at, true).expect("still watching");
        }
        assert_eq!(at - t0, Duration::from_millis(1550));
        // A window came to the front meanwhile, so the watch goes on, at the pace it has.
        assert_eq!(watch.start(t0 + Duration::from_millis(1450)), None);
        assert_eq!(
            watch.checked(at, true),
            Some(SLOWEST),
            "the heartbeat stays off for as long as this runs"
        );
    }

    #[test]
    fn a_new_white_level_ends_the_wait_after_its_notice() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        watch.follow(t0);
        assert!(!watch.may_restore(t0 + CLOSE));
        // The level the notice was about shows at the next check: the slider, not an HDR switch.
        watch.level_followed();
        assert!(
            watch.may_restore(t0 + CLOSE),
            "the ramp Windows resets after the slider is put back at once"
        );
        // The next step of the slider starts the wait again, until its level shows too.
        watch.follow(t0 + CLOSE);
        assert!(!watch.may_restore(t0 + CLOSE * 2));
        watch.level_followed();
        assert!(watch.may_restore(t0 + CLOSE * 2));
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

    /// Runs checks from `first` until the watch ends, no ramp put back. Returns how many there were,
    /// and how many of them read the displays.
    fn scans(watch: &mut Watch, first: Instant) -> (usize, usize) {
        let (mut at, mut checks, mut scans) = (first, 0, 0);
        loop {
            checks += 1;
            scans += usize::from(watch.scans(at));
            match watch.checked(at, false) {
                Some(wait) => at += wait,
                None => return (checks, scans),
            }
        }
    }

    #[test]
    fn a_window_coming_to_the_front_reads_no_display() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        let wait = watch.start(t0).expect("starts the timer");
        assert!(watch.active(t0 + wait) && !watch.scans(t0 + wait), "the heartbeat still reads them");
        assert_eq!(scans(&mut watch, t0 + wait), (40, 0), "40 ramp checks in 2 s, and no display scan");
    }

    #[test]
    fn a_monitor_notice_reads_the_displays_at_every_check_for_its_span() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        let wait = watch.follow(t0).expect("starts the timer");
        assert_eq!(scans(&mut watch, t0 + wait), (40, 40));
    }

    #[test]
    fn a_window_coming_to_the_front_after_a_monitor_notice_extends_only_the_ramp_checks() {
        let (mut watch, t0) = (Watch::default(), Instant::now());
        let wait = watch.follow(t0).expect("starts the timer");
        assert_eq!(watch.start(t0 + Duration::from_secs(1)), None, "already running");
        assert_eq!(scans(&mut watch, t0 + wait), (60, 40), "the notice's 2 s, then 1 s of ramps only");
        // The displays settling after the notice turned out to be a display event: the watch it stopped
        // starts again, and reads the displays only for what is left of the notice's span.
        let mut watch = Watch::default();
        watch.follow(t0);
        watch.stop();
        assert!(!watch.scans(t0 + CLOSE), "stopped");
        let later = t0 + Duration::from_millis(1500);
        watch.start(later);
        assert!(watch.scans(later + CLOSE));
        assert!(!watch.scans(t0 + SPAN + CLOSE));
        assert!(watch.active(t0 + SPAN + CLOSE));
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
