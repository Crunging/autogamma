//! Keeping each display's correction on the hardware.
//!
//! Fullscreen-exclusive games, driver resets, display-mode changes and other gamma tools all
//! overwrite the hardware ramp without telling anyone. Like Gloam's ramp guard, the
//! [`GammaController`] remembers what it wrote to each display, and on every
//! [`verify_and_restore`](GammaController::verify_and_restore) it reads the ramp back (which is
//! cheap) and writes it again when it has drifted.
//!
//! A write the display does not take (a busy driver, a display still waking up) is written again
//! with a growing delay rather than given up on. Only a driver that turns the same ramp into the
//! same other ramp twice, seconds apart, is taken to transform ramps, and its displays are no
//! longer verified.
//!
//! Read-back cannot see everything: after a wake, an unlock or a display powering on, a driver
//! can drop the ramp while still reporting it. [`reassert`](GammaController::reassert) writes
//! every guarded ramp again for those moments.
//!
//! Taking a correction off is guarded too, and this is the invariant: once identity is asked for on
//! a display, the controller reads identity back there or keeps writing it at every check. A write
//! that fails, one the display ignores, one whose read-back fails, and one that leaves an older ramp
//! of ours showing are all retried, so a correction never outlives the decision to drop it, whatever
//! was written before. Only a new ramp, the display going away, or a driver found to transform
//! ramps (where identity never reads back as identity) ends a release sooner. A display whose new
//! ramp could not be written may still hold an older one of ours, so shutdown owes it identity as
//! well.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::displays::{Display, DisplayId};
use crate::lut::{GammaRamp, RAMP_MATCH_TOLERANCE};
use crate::ramp::{self, GdiRamps, RampError};

/// Access to displays' hardware gamma ramps, by GDI name. [`GdiRamps`] is the real thing.
/// Tests substitute a fake.
pub trait RampDevice {
    /// Reads the current ramp of display `gdi_name`.
    fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError>;

    /// Writes `ramp` to display `gdi_name`.
    fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError>;
}

impl RampDevice for GdiRamps {
    fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
        ramp::read_ramp(gdi_name)
    }

    fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
        ramp::write_ramp(gdi_name, ramp)
    }
}

/// Applies gamma ramps to displays and guards them against being overwritten.
///
/// A display is *guarded* from the moment a ramp is [`set`](Self::set) on it until it is set
/// back to `None`, its display goes away or it is [released](Self::release_all). While guarded,
/// [`verify_and_restore`](Self::verify_and_restore) re-asserts the ramp whenever the hardware
/// no longer holds it. A display set back to `None` whose identity has not read back yet is
/// *releasing* until it does, a new ramp supersedes it, or its display goes away. A display whose
/// ramp write failed is *unsettled*: nothing re-asserts it (the caller retries what it wants), but
/// [`release_all`](Self::release_all) restores identity on it.
///
/// Nothing is restored on drop, because writing hardware during unwinding is the wrong time
/// for side effects. Call [`release_all`](Self::release_all) on shutdown.
#[derive(Debug)]
pub struct GammaController<D = GdiRamps> {
    device: D,
    guarded: HashMap<DisplayId, Guard>,
    /// Displays owed identity that has not read back yet, each guarded with identity.
    releasing: HashMap<DisplayId, Guard>,
    /// Displays whose last ramp write failed, each with the identity it is owed at shutdown.
    unsettled: HashMap<DisplayId, Guard>,
}

/// How long to wait before writing a ramp again after a write that did not show on read-back.
/// It doubles with each further miss in a row, up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(1);
/// The longest wait between writes that do not show on read-back. A display that ignores writes
/// for a while (waking up, busy driver) still gets its ramp within this long of accepting them.
const RETRY_MAX: Duration = Duration::from_secs(30);
/// How long after a write first reads back as some other ramp the same must be seen after a write
/// again before the driver is taken to transform ramps. A mode or HDR switch can reset the ramp
/// just after a write lands and then ignore writes for a moment, which looks the same for that
/// long. A driver that transforms ramps keeps doing so, so the verdict can wait.
const TRANSFORM_SPAN: Duration = Duration::from_secs(10);

/// What the controller wrote to a display and still has to keep there: a correction, or, for a
/// display being released, identity until read-back shows it.
#[derive(Debug)]
struct Guard {
    /// Where the ramp goes. It follows the display when the topology renames it.
    gdi_name: String,
    ramp: GammaRamp,
    /// Cleared once the same write reads back as the same other ramp twice, [`TRANSFORM_SPAN`]
    /// apart: the driver
    /// transforms ramps, and re-asserting a ramp that can never match would rewrite (and flash)
    /// the display on every check.
    verifiable: bool,
    /// Set while the last write of `ramp` did not show on read-back.
    retry: Option<Retry>,
}

/// A write that read-back did not confirm, and when to try again.
#[derive(Debug, Default)]
struct Retry {
    /// Writes in a row that did not show.
    misses: u32,
    /// No write before this. `None`: at the next check.
    not_before: Option<Instant>,
    /// What read-back showed after a write that changed the display, though not to our ramp, and
    /// not to identity either (that is a reset). A write [`TRANSFORM_SPAN`] later that reads back
    /// the same shows that the driver transforms ramps.
    transformed: Option<Sighting>,
}

/// A ramp read back after a write, in place of the one written.
#[derive(Debug)]
struct Sighting {
    ramp: GammaRamp,
    /// When a check first saw it. `None` until one does: [`set`](GammaController::set) has no
    /// clock, so a sighting there is timed from the next.
    since: Option<Instant>,
}

/// What a write did, as far as read-back can tell.
#[derive(Debug)]
enum Echo {
    /// Read-back shows the ramp.
    Took,
    /// Read-back failed. A guard takes that as [`Took`](Self::Took), since a display it cannot see
    /// leaves nothing to doubt, but it does not confirm a release.
    Unread,
    /// Read-back shows `after` instead. `changed`: that also differs from what the display showed
    /// before, so the write did something, just not what was asked. Otherwise it was ignored.
    Missed { after: Box<GammaRamp>, changed: bool },
}

impl Guard {
    /// A release of the display at `gdi_name`: identity, owed until read-back shows it.
    /// `verifiable` carries over from what the display was guarded with before.
    const fn release(gdi_name: String, verifiable: bool) -> Self {
        Self { gdi_name, ramp: GammaRamp::IDENTITY, verifiable, retry: None }
    }

    /// Whether a retry is waiting out its backoff at `now`.
    fn backing_off(&self, now: Instant) -> bool {
        self.retry.as_ref().and_then(|retry| retry.not_before).is_some_and(|not_before| now < not_before)
    }

    /// Records what writing `self.ramp` did. A miss schedules another write: at the next check
    /// without `now`, else after a backoff from `now`. Returns whether the ramp showed (or
    /// read-back failed).
    fn record(&mut self, id: &DisplayId, echo: Echo, now: Option<Instant>) -> bool {
        let Echo::Missed { after, changed } = echo else {
            self.retry = None;
            return true;
        };
        let retry = self.retry.get_or_insert_with(Retry::default);
        match &mut retry.transformed {
            Some(seen) if after.matches(&seen.ramp, RAMP_MATCH_TOLERANCE) => {
                let since = now.map(|now| (now, *seen.since.get_or_insert(now)));
                if since.is_some_and(|(now, since)| now.saturating_duration_since(since) >= TRANSFORM_SPAN) {
                    warn!(
                        display = %id,
                        deviation = after.max_abs_diff(&self.ramp),
                        "gamma ramp read-back never matches what was written; no longer verifying this display"
                    );
                    self.verifiable = false;
                    self.retry = None;
                    return false;
                }
            }
            // Identity is what a reset leaves, not what a driver makes of a correction, and a
            // correction is what a dropped release leaves, not what a driver makes of identity: a
            // display that shows either has not taken the write, however long that lasts.
            transformed if changed => {
                let undone = if self.ramp.is_identity() {
                    after.is_hdr_correction(RAMP_MATCH_TOLERANCE)
                } else {
                    after.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE)
                };
                *transformed = (!undone).then_some(Sighting { ramp: *after, since: now });
            }
            _ => {}
        }
        retry.miss(now);
        debug!(display = %id, misses = retry.misses, changed, "gamma ramp did not show; retrying");
        false
    }

    /// Records a write that failed outright: try again after a backoff from `now`.
    fn write_failed(&mut self, now: Instant) {
        self.retry.get_or_insert_with(Retry::default).miss(Some(now));
    }
}

impl Retry {
    /// Starts the pacing over, and times a sighting afresh from the next one: after a wake or a
    /// display change, a display that ignored writes may take them now, and what it read back
    /// before says little about its driver.
    const fn restart(&mut self) {
        self.misses = 0;
        self.not_before = None;
        if let Some(seen) = &mut self.transformed {
            seen.since = None;
        }
    }

    fn miss(&mut self, now: Option<Instant>) {
        self.misses = self.misses.saturating_add(1);
        self.not_before = now.map(|now| now + backoff(self.misses));
    }
}

/// How long to wait after the `misses`-th write in a row that did not show: [`RETRY_FIRST`],
/// doubling, at most [`RETRY_MAX`].
fn backoff(misses: u32) -> Duration {
    let doublings = misses.saturating_sub(1).min(16);
    RETRY_FIRST.saturating_mul(1 << doublings).min(RETRY_MAX)
}

/// Writes `ramp` to `gdi_name` and reads it back. `before` is what the display showed just
/// before, if known.
fn write_checked<D: RampDevice>(
    device: &mut D,
    gdi_name: &str,
    ramp: &GammaRamp,
    before: Option<&GammaRamp>,
) -> Result<Echo, RampError> {
    device.write(gdi_name, ramp)?;
    let Ok(after) = device.read(gdi_name) else { return Ok(Echo::Unread) };
    if after.matches(ramp, RAMP_MATCH_TOLERANCE) {
        return Ok(Echo::Took);
    }
    let changed = before.is_none_or(|before| !after.matches(before, RAMP_MATCH_TOLERANCE));
    Ok(Echo::Missed { after: Box::new(after), changed })
}

/// Writes identity for `release` (a [`Guard::release`]) and reads it back. `Ok` once read-back
/// shows identity. Otherwise the error says why not, and the release is still owed: the write
/// failed, read-back failed ([`RampError::Read`]), or read-back shows some other ramp
/// ([`RampError::Ignored`]), whatever it is. The one exception is a display whose driver
/// transforms ramps ([`Guard::verifiable`] cleared, before or by this write): identity cannot read
/// back there, so a write that succeeds is all there is to go on. `now` times what read-back shows,
/// as for a guard.
fn write_release<D: RampDevice>(
    device: &mut D,
    id: &DisplayId,
    release: &mut Guard,
    now: Option<Instant>,
) -> Result<(), RampError> {
    let gdi_name = release.gdi_name.clone();
    if !release.verifiable {
        return device.write(&gdi_name, &GammaRamp::IDENTITY);
    }
    let before = device.read(&gdi_name).ok();
    match write_checked(device, &gdi_name, &GammaRamp::IDENTITY, before.as_ref())? {
        Echo::Took => Ok(()),
        Echo::Unread => Err(RampError::Read(gdi_name)),
        missed @ Echo::Missed { .. } => {
            release.record(id, missed, now);
            if release.verifiable { Err(RampError::Ignored(gdi_name)) } else { Ok(()) }
        }
    }
}

impl GammaController {
    /// A controller driving the real GDI gamma ramps.
    #[must_use]
    pub fn new() -> Self {
        Self::with_device(GdiRamps)
    }
}

impl Default for GammaController {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: RampDevice> GammaController<D> {
    /// A controller driving `device`.
    #[must_use]
    pub fn with_device(device: D) -> Self {
        Self { device, guarded: HashMap::new(), releasing: HashMap::new(), unsettled: HashMap::new() }
    }

    /// Puts `ramp` on `display` and guards it, or with `None`, restores the identity ramp and
    /// stops guarding.
    ///
    /// Setting the ramp a display is already guarded with does not write again: a drift since
    /// then is [`verify_and_restore`](Self::verify_and_restore)'s job. `None` always writes
    /// identity, even to a display this controller never touched, so a ramp left behind by a
    /// crashed run is cleared too. Identity also discards any calibration ramp another tool
    /// loaded, so only call this for displays you manage.
    ///
    /// A ramp is read back after it is written, along with what the display showed before, so a
    /// write that does not show is retried at the next check and a driver that transforms ramps
    /// is recognized (see [`verify_and_restore`](Self::verify_and_restore)).
    ///
    /// If writing a ramp fails, the display is left unguarded and unsettled. Its state is unknown,
    /// and re-asserting a ramp the caller has moved on from would be wrong, but it may still hold
    /// an earlier ramp of ours, so [`release_all`](Self::release_all) restores identity on it.
    ///
    /// Identity is read back as well. Until read-back shows it, the display is releasing (the
    /// invariant in the module docs): the error says why it has not shown yet, and
    /// [`verify_and_restore`](Self::verify_and_restore) and [`release_all`](Self::release_all) try
    /// again, whatever the display shows meanwhile.
    pub fn set(&mut self, display: &Display, ramp: Option<&GammaRamp>) -> Result<(), RampError> {
        // (Bound up front: tracing's macros import a `display` function that would shadow it.)
        let Display { id, gdi_name, .. } = display;

        let Some(ramp) = ramp else {
            let verifiable = self.forget(id, gdi_name);
            debug!(display = %id, %gdi_name, "restoring identity ramp");
            let mut release = Guard::release(gdi_name.clone(), verifiable);
            let result = write_release(&mut self.device, id, &mut release, None);
            if result.is_err() {
                self.releasing.insert(id.clone(), release);
            }
            return result;
        };

        if let Some(guard) = self.guarded.get(id)
            && guard.ramp == *ramp
            && guard.gdi_name == *gdi_name
        {
            return Ok(());
        }

        let verifiable = self.forget(id, gdi_name);
        self.write_guarded(id, gdi_name, ramp, verifiable)
    }

    /// Restores identity on `display` if it shows a correction [`GammaRamp::hdr_correction`]
    /// builds ([`GammaRamp::is_hdr_correction`]), whoever wrote it: a run that crashed or was
    /// killed leaves its correction behind. Any other ramp (another program's calibration, say) is
    /// left alone. A display this controller wrote to is released as [`set`](Self::set) with
    /// `None` releases it. Returns whether identity was written.
    ///
    /// If identity does not read back, the display is releasing, as after `set`.
    pub fn release_if_ours(&mut self, display: &Display) -> Result<bool, RampError> {
        let Display { id, gdi_name, .. } = display;
        if self.guarded.contains_key(id) || self.releasing.contains_key(id) || self.unsettled.contains_key(id)
        {
            return self.set(display, None).map(|()| true);
        }
        let current = self.device.read(gdi_name)?;
        if current.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE) {
            return Ok(false);
        }
        if !current.is_hdr_correction(RAMP_MATCH_TOLERANCE) {
            debug!(display = %id, ramp = ?current, "gamma ramp is not a correction of ours; leaving it");
            return Ok(false);
        }
        info!(display = %id, %gdi_name, "clearing a gamma correction an earlier run left behind");
        self.set(display, None).map(|()| true)
    }

    /// Writes `ramp` to `id` and guards it, or leaves `id` unsettled if the write fails.
    /// `verifiable` is the verdict on its driver so far.
    fn write_guarded(
        &mut self,
        id: &DisplayId,
        gdi_name: &str,
        ramp: &GammaRamp,
        verifiable: bool,
    ) -> Result<(), RampError> {
        let written = if verifiable {
            let before = self.device.read(gdi_name).ok();
            write_checked(&mut self.device, gdi_name, ramp, before.as_ref())
        } else {
            self.device.write(gdi_name, ramp).map(|()| Echo::Took)
        };
        let echo = match written {
            Ok(echo) => echo,
            Err(error) => {
                self.unsettled.insert(id.clone(), Guard::release(gdi_name.to_owned(), verifiable));
                return Err(error);
            }
        };
        debug!(display = %id, %gdi_name, ?ramp, "applied gamma ramp");
        let mut guard = Guard { gdi_name: gdi_name.to_owned(), ramp: ramp.clone(), verifiable, retry: None };
        guard.record(id, echo, None);
        self.guarded.insert(id.clone(), guard);
        Ok(())
    }

    /// Reads back every guarded display's ramp and rewrites any that no longer match what was
    /// written, within [`RAMP_MATCH_TOLERANCE`]. `now` paces retries. Returns how many rewrites
    /// showed on read-back. This is Gloam's `VerifyAndRestoreRamps`, except that a rewrite that
    /// does not show is not given up on at once:
    ///
    /// - A display whose ramp cannot be read counts as matching, because a display we cannot
    ///   see is not worth fighting.
    /// - If read-back after a rewrite still shows what the display held before, the write was
    ///   dropped (a busy driver, a display still waking up). It is written again after
    ///   [`RETRY_FIRST`], doubling with each further miss up to [`RETRY_MAX`], and stays verified.
    /// - If read-back shows another ramp again, and a write of the same ramp at least
    ///   [`TRANSFORM_SPAN`] later reads back the same, the driver transforms ramps. The display
    ///   stays guarded against `set` changes but is no longer verified. One odd read-back is not
    ///   enough, nor a few in a row: a mode or HDR switch can reset the ramp just after a write
    ///   lands and ignore the retries for a moment.
    ///
    /// It also writes identity again on every releasing display, at every check (see
    /// [`retry_releases`](Self::retry_releases)).
    pub fn verify_and_restore(&mut self, now: Instant) -> usize {
        self.retry_releases(now);
        let mut restored = 0;
        for (id, guard) in self.guarded.iter_mut().filter(|(_, guard)| guard.verifiable) {
            if guard.backing_off(now) {
                continue;
            }
            let current = match self.device.read(&guard.gdi_name) {
                Ok(current) => current,
                Err(error) => {
                    debug!(display = %id, %error, "cannot read gamma ramp back; not guarding it this time");
                    continue;
                }
            };
            if current.matches(&guard.ramp, RAMP_MATCH_TOLERANCE) {
                guard.retry = None;
                continue;
            }

            // With no retry pending, our ramp was on the display: something else replaced it.
            if guard.retry.is_none() {
                info!(
                    display = %id,
                    gdi_name = %guard.gdi_name,
                    deviation = current.max_abs_diff(&guard.ramp),
                    "gamma ramp was overwritten externally; restoring"
                );
            }
            match write_checked(&mut self.device, &guard.gdi_name, &guard.ramp, Some(&current)) {
                Ok(echo) => {
                    if guard.record(id, echo, Some(now)) {
                        restored += 1;
                    }
                }
                Err(error) => {
                    warn!(display = %id, %error, "could not restore gamma ramp");
                    guard.write_failed(now);
                }
            }
        }
        restored
    }

    /// Writes every guarded display's ramp again, even where read-back says it is still there.
    /// Call this once the displays have settled after a wake from sleep, an unlock or a display
    /// powering back on: a driver can reset the hardware ramp then while read-back still reports
    /// the one written before, so [`verify_and_restore`](Self::verify_and_restore) would never
    /// notice. A rewrite that does not show is retried like one from `verify_and_restore`, paced
    /// from `now`, and a retry pending from before starts its pacing over: these are the moments
    /// writes start to take again. Returns how many rewrites showed on read-back.
    pub fn reassert(&mut self, now: Instant) -> usize {
        let mut shown = 0;
        for (id, guard) in &mut self.guarded {
            if let Some(retry) = &mut guard.retry {
                retry.restart();
            }
            let written = if guard.verifiable {
                let before = self.device.read(&guard.gdi_name).ok();
                write_checked(&mut self.device, &guard.gdi_name, &guard.ramp, before.as_ref())
            } else {
                self.device.write(&guard.gdi_name, &guard.ramp).map(|()| Echo::Took)
            };
            match written {
                Ok(echo) => {
                    debug!(display = %id, gdi_name = %guard.gdi_name, "re-asserted gamma ramp");
                    if guard.record(id, echo, Some(now)) {
                        shown += 1;
                    }
                }
                Err(error) => {
                    warn!(display = %id, %error, "could not re-assert gamma ramp");
                    guard.write_failed(now);
                }
            }
        }
        shown
    }

    /// Starts the pacing of every guarded display's pending rewrite over: the next check writes
    /// it, and a miss waits [`RETRY_FIRST`] again rather than up to [`RETRY_MAX`]. Call this once
    /// display events settle, when a display that ignored writes may take them again. What
    /// read-back showed before, on guarded and releasing displays alike, no longer counts toward
    /// a verdict that the driver transforms ramps.
    pub fn restart_retries(&mut self) {
        let guards = self.guarded.values_mut().chain(self.releasing.values_mut());
        for retry in guards.filter_map(|guard| guard.retry.as_mut()) {
            retry.restart();
        }
    }

    /// Writes identity again on every releasing display, and stops once it reads back (see
    /// [`write_release`]). Unlike a guard's rewrite, this is not paced: a correction left over
    /// HDR content is the worst this controller can do, and an identity write never makes a
    /// display show anything worse. A display that goes away stops being retried with
    /// [`update_displays`](Self::update_displays).
    fn retry_releases(&mut self, now: Instant) {
        self.releasing.retain(|id, release| match write_release(&mut self.device, id, release, Some(now)) {
            Ok(()) => {
                info!(display = %id, gdi_name = %release.gdi_name, "restored identity ramp after an earlier failure");
                false
            }
            Err(error) => {
                debug!(display = %id, %error, "identity ramp has not shown yet; retrying");
                true
            }
        });
    }

    /// Takes `id` out of the guarded, releasing and unsettled displays. Returns whether read-back
    /// can still be trusted on it at `gdi_name`: a driver that transforms ramps keeps doing so, so
    /// the verdict carries over unless the display has moved to another GDI name.
    fn forget(&mut self, id: &DisplayId, gdi_name: &str) -> bool {
        [self.guarded.remove(id), self.releasing.remove(id), self.unsettled.remove(id)]
            .into_iter()
            .flatten()
            .all(|guard| guard.verifiable || guard.gdi_name != gdi_name)
    }

    /// Reconciles the guarded, releasing and unsettled displays with a fresh enumeration after a
    /// topology change. Displays that are gone are forgotten, so nothing is retried against a
    /// display that is no longer there, and those whose GDI name changed are followed to the new
    /// name, with read-back verification re-enabled since the driver path may differ.
    pub fn update_displays(&mut self, displays: &[Display]) {
        let mut follow = |id: &DisplayId, guard: &mut Guard| {
            let Some(current) = displays.iter().find(|candidate| candidate.id == *id) else {
                debug!(display = %id, "display is gone; forgetting it");
                return false;
            };
            if current.gdi_name != guard.gdi_name {
                debug!(display = %id, from = %guard.gdi_name, to = %current.gdi_name, "display was renamed");
                guard.gdi_name.clone_from(&current.gdi_name);
                guard.verifiable = true;
                guard.retry = None;
            }
            true
        };
        self.guarded.retain(&mut follow);
        self.releasing.retain(&mut follow);
        self.unsettled.retain(follow);
    }

    /// Restores identity on every guarded, releasing or unsettled display and stops guarding all
    /// of them. Call this on shutdown. Returns the displays where identity did not read back;
    /// those stay releasing, so [`verify_and_restore`](Self::verify_and_restore) and calling this
    /// again retry them.
    pub fn release_all(&mut self) -> Vec<(DisplayId, RampError)> {
        let owed: Vec<(DisplayId, Guard)> = self
            .guarded
            .drain()
            .map(|(id, guard)| (id, Guard::release(guard.gdi_name, guard.verifiable)))
            .chain(self.releasing.drain())
            .chain(self.unsettled.drain())
            .collect();
        let mut failures = Vec::new();
        for (id, mut release) in owed {
            match write_release(&mut self.device, &id, &mut release, None) {
                Ok(()) => debug!(display = %id, "restored identity ramp"),
                Err(error) => {
                    warn!(display = %id, %error, "could not restore identity ramp");
                    self.releasing.insert(id.clone(), release);
                    failures.push((id, error));
                }
            }
        }
        failures
    }

    /// The ramp `id` is guarded with, once read-back has shown it there (or could not be read).
    /// `None` while a write of it that did not show is being retried: the display most likely
    /// still shows something else.
    #[must_use]
    pub fn applied(&self, id: &DisplayId) -> Option<&GammaRamp> {
        self.guarded.get(id).filter(|guard| guard.retry.is_none()).map(|guard| &guard.ramp)
    }

    /// Whether any display may hold a ramp of ours: guarded, releasing or unsettled. These are
    /// exactly the displays [`release_all`](Self::release_all) writes identity to.
    #[must_use]
    pub fn owes_identity(&self) -> bool {
        !(self.guarded.is_empty() && self.releasing.is_empty() && self.unsettled.is_empty())
    }

    /// Whether `id` is owed an identity ramp that has not read back yet. Its hardware most likely
    /// still holds the ramp it had.
    #[must_use]
    pub fn is_releasing(&self, id: &DisplayId) -> bool {
        self.releasing.contains_key(id)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use super::*;
    use crate::displays::Rect;
    use crate::lut::{GammaTarget, RAMP_SIZE};

    /// Simulated ramp hardware. Never touches a real display.
    #[derive(Default)]
    struct FakeRamps {
        hardware: HashMap<String, GammaRamp>,
        /// Every accepted write, including ignored and garbled ones.
        writes: Vec<(String, GammaRamp)>,
        /// Applied to every written ramp, like a driver that quantizes or remaps.
        transform: Option<fn(&GammaRamp) -> GammaRamp>,
        unreadable: bool,
        /// The next this many reads fail, like a display caught mid mode change.
        failed_reads: usize,
        reject_writes: bool,
        /// The next this many writes succeed but leave the hardware as it was, like a display
        /// that is still waking up.
        ignore_writes: usize,
        /// The next write lands as this ramp instead, like a driver caught mid mode change.
        garble_next: Option<GammaRamp>,
        /// Reads report the last ramp written rather than what the hardware holds, like a driver
        /// that reset the ramp on wake without saying so.
        stale_reads: bool,
    }

    impl FakeRamps {
        fn on(&self, gdi_name: &str) -> &GammaRamp {
            self.hardware.get(gdi_name).unwrap_or(&GammaRamp::IDENTITY)
        }
    }

    impl RampDevice for FakeRamps {
        fn read(&mut self, gdi_name: &str) -> Result<GammaRamp, RampError> {
            if self.unreadable || self.failed_reads > 0 {
                self.failed_reads = self.failed_reads.saturating_sub(1);
                return Err(RampError::Read(gdi_name.to_owned()));
            }
            let last_written = self.writes.iter().rev().find(|(name, _)| name == gdi_name);
            match last_written {
                Some((_, ramp)) if self.stale_reads => Ok(ramp.clone()),
                _ => Ok(self.on(gdi_name).clone()),
            }
        }

        fn write(&mut self, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
            if self.reject_writes {
                return Err(RampError::Write(gdi_name.to_owned()));
            }
            self.writes.push((gdi_name.to_owned(), ramp.clone()));
            if self.ignore_writes > 0 {
                self.ignore_writes -= 1;
                return Ok(());
            }
            let stored = self
                .garble_next
                .take()
                .unwrap_or_else(|| self.transform.map_or_else(|| ramp.clone(), |transform| transform(ramp)));
            self.hardware.insert(gdi_name.to_owned(), stored);
            Ok(())
        }
    }

    /// `secs` into the test, on a clock shared by all tests.
    fn at(secs: u64) -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now) + Duration::from_secs(secs)
    }

    fn display(n: u8) -> Display {
        Display {
            id: DisplayId(format!(r"\\?\DISPLAY#TEST{n}")),
            gdi_name: format!(r"\\.\DISPLAY{n}"),
            friendly_name: format!("Test {n}"),
            hmonitor: isize::from(n),
            rect: Rect::default(),
            hdr: true,
            sdr_white_nits: 203.0,
        }
    }

    fn correction() -> GammaRamp {
        GammaRamp::hdr_correction(GammaTarget::Gamma22, 203.0, true)
    }

    fn controller() -> GammaController<FakeRamps> {
        GammaController::with_device(FakeRamps::default())
    }

    impl GammaController<FakeRamps> {
        /// Whether `id` is guarded and its read-back is still verified. `None` if it is not guarded.
        fn is_verifiable(&self, id: &DisplayId) -> Option<bool> {
            self.guarded.get(id).map(|guard| guard.verifiable)
        }
    }

    #[test]
    fn set_writes_and_guards() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        assert_eq!(ctl.applied(&d1.id), Some(&correction()));
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
    }

    #[test]
    fn setting_the_same_ramp_again_does_not_rewrite() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d1, Some(&correction())).unwrap();
        assert_eq!(ctl.device.writes.len(), 1);

        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        ctl.set(&d1, Some(&other)).unwrap();
        assert_eq!(ctl.device.writes.len(), 2);
        assert_eq!(ctl.applied(&d1.id), Some(&other));
    }

    #[test]
    fn none_restores_identity_and_stops_guarding() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d1, None).unwrap();
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert_eq!(ctl.applied(&d1.id), None);

        // Unguarded: an external change is left alone.
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn none_clears_a_display_never_touched() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.set(&d1, None).unwrap();
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn restores_an_overwritten_ramp() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();
        assert_eq!(ctl.verify_and_restore(at(0)), 0);

        // A game resets display 1 to identity.
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        assert_eq!(ctl.verify_and_restore(at(0)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
    }

    #[test]
    fn tolerates_driver_quantization() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        let mut quantized = correction();
        for word in &mut quantized.green {
            *word &= !0x3f; // 10-bit hardware
        }
        ctl.device.hardware.insert(d1.gdi_name.clone(), quantized);
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
    }

    #[test]
    fn stops_verifying_a_display_whose_readback_never_matches() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(|_| GammaRamp::uniform([0x8000; RAMP_SIZE]));
        ctl.set(&d1, Some(&correction())).unwrap();
        // Setting the ramp turned identity into the other ramp: one sign of a transform.
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));

        // Rewrites keep reading back the same other ramp. Once one does TRANSFORM_SPAN after the
        // first check saw it, the driver transforms, and nothing is rewritten any more.
        let mut written_at = Vec::new();
        for second in 0..=60 {
            let writes = ctl.device.writes.len();
            assert_eq!(
                ctl.verify_and_restore(at(second)),
                0,
                "a rewrite that does not show restores nothing"
            );
            if ctl.device.writes.len() > writes {
                written_at.push(second);
            }
            assert_eq!(ctl.is_verifiable(&d1.id), Some(second < 14), "at {second} s");
        }
        assert_eq!(written_at, [0, 2, 6, 14]);

        // The verdict survives a new ramp on the same display.
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        ctl.set(&d1, Some(&other)).unwrap();
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false));
    }

    #[test]
    fn keeps_retrying_a_write_the_display_ignores() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // The display comes back from sleep with identity and ignores the next three writes.
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.ignore_writes = 3;

        // Each miss doubles the wait before the next write: 1 s, 2 s, 4 s.
        let mut written_at = Vec::new();
        for second in 0..=10 {
            let writes = ctl.device.writes.len();
            let restored = ctl.verify_and_restore(at(second));
            if ctl.device.writes.len() > writes {
                written_at.push((second, restored));
            }
            assert_eq!(ctl.is_verifiable(&d1.id), Some(true), "at {second} s");
        }
        assert_eq!(written_at, [(0, 0), (1, 0), (3, 0), (7, 1)]);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn one_odd_readback_does_not_stop_verification() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // A game resets the ramp, and the restore lands mid mode change as something else.
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.garble_next = Some(GammaRamp::uniform([0x8000; RAMP_SIZE]));
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));

        // The retry takes.
        assert_eq!(ctl.verify_and_restore(at(1)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
    }

    #[test]
    fn a_reset_mid_switch_and_an_ignored_retry_do_not_stop_verification() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // A game resets the ramp. The restore lands, but an HDR switch resets the ramp to identity
        // before the read-back...
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        ctl.device.garble_next = Some(GammaRamp::IDENTITY);
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        // ...and ignores the next two writes while it finishes: identity again after each.
        ctl.device.ignore_writes = 2;
        let restored: Vec<usize> = (1..=10).map(|second| ctl.verify_and_restore(at(second))).collect();
        assert_eq!(restored, [0, 0, 0, 0, 0, 0, 1, 0, 0, 0], "retried at 1 s, 3 s and 7 s");
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn a_display_that_stays_reset_is_retried_however_long_it_ignores_writes() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // As above, but the display goes on ignoring writes for a minute.
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        ctl.device.garble_next = Some(GammaRamp::IDENTITY);
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        ctl.device.ignore_writes = usize::MAX;
        for second in 1..=60 {
            assert_eq!(ctl.verify_and_restore(at(second)), 0);
            assert_eq!(ctl.is_verifiable(&d1.id), Some(true), "at {second} s");
        }
        // Identity is no transform of a correction, so the write that finally lands is seen to.
        ctl.device.ignore_writes = 0;
        let restored: usize = (61..=91).map(|second| ctl.verify_and_restore(at(second))).sum();
        assert_eq!(restored, 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn retry_backoff_doubles_up_to_its_cap() {
        let waits: Vec<u64> = (1..=7).map(|misses| backoff(misses).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(backoff(u32::MAX), RETRY_MAX);
    }

    #[test]
    fn reassert_rewrites_a_ramp_the_driver_dropped_while_reporting_it() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();
        // Back from sleep, display 1's driver reset the ramp but still reports ours.
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.stale_reads = true;
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert!(ctl.device.on(&d1.gdi_name).is_identity(), "read-back cannot tell");

        assert_eq!(ctl.reassert(at(1)), 2);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        assert_eq!(ctl.device.on(&d2.gdi_name), &correction());
        assert_eq!(ctl.device.writes.len(), 4);
    }

    #[test]
    fn a_reassert_the_display_ignores_is_retried() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.ignore_writes = 1;
        assert_eq!(ctl.reassert(at(0)), 0);
        assert_eq!(ctl.verify_and_restore(at(1)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    /// Sets the correction on `d`, then has the display reset it and ignore every write from 0 s
    /// to 31 s, by when the retries are 30 s apart: the next is due at 61 s.
    fn ignored_for_half_a_minute(ctl: &mut GammaController<FakeRamps>, d: &Display) {
        ctl.set(d, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.ignore_writes = usize::MAX;
        for second in 0..=31 {
            assert_eq!(ctl.verify_and_restore(at(second)), 0);
        }
        assert_eq!(ctl.verify_and_restore(at(32)), 0, "backing off");
        ctl.device.ignore_writes = 0;
    }

    #[test]
    fn a_reassert_starts_the_retry_pacing_over() {
        let (mut ctl, d1) = (controller(), display(1));
        ignored_for_half_a_minute(&mut ctl, &d1);
        // The wake's rewrite is ignored too, but the display takes the retry a second later.
        ctl.device.ignore_writes = 1;
        assert_eq!(ctl.reassert(at(33)), 0);
        assert_eq!(ctl.verify_and_restore(at(34)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn settled_display_events_start_the_retry_pacing_over() {
        let (mut ctl, d1) = (controller(), display(1));
        ignored_for_half_a_minute(&mut ctl, &d1);
        ctl.restart_retries();
        assert_eq!(ctl.verify_and_restore(at(33)), 1, "written at the next check");
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn a_readback_from_before_a_wake_does_not_count_toward_a_transform() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // Just before sleep, a reset lands on our restore: identity reads back.
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        ctl.device.garble_next = Some(GammaRamp::IDENTITY);
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        // After the wake, the display ignores the first rewrite and still shows identity: the same
        // read-back, long after, but no sign of a transform.
        ctl.device.ignore_writes = 1;
        assert_eq!(ctl.reassert(at(100)), 0);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
        assert_eq!(ctl.verify_and_restore(at(101)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    /// Another program's ramp: a calibration curve, nothing like ours.
    fn theirs() -> GammaRamp {
        GammaRamp::from_lut(&[0.02, 0.95], false)
    }

    /// Runs the guard once a second from `from` to `to` (inclusive) while another program writes
    /// its ramp just before every check. Returns the seconds at which we wrote.
    fn fight(ctl: &mut GammaController<FakeRamps>, d: &Display, from: u64, to: u64) -> Vec<u64> {
        let mut wrote = Vec::new();
        for second in from..=to {
            ctl.device.hardware.insert(d.gdi_name.clone(), theirs());
            let writes = ctl.device.writes.len();
            ctl.verify_and_restore(at(second));
            if ctl.device.writes.len() > writes {
                wrote.push(second);
            }
        }
        wrote
    }

    #[test]
    fn keeps_restoring_a_ramp_another_program_keeps_overwriting() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // Overwritten before every check for a minute: restored every time, never given up on.
        assert_eq!(fight(&mut ctl, &d1, 0, 59), (0..=59).collect::<Vec<_>>());
        assert_eq!(ctl.applied(&d1.id), Some(&correction()));
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn clears_a_correction_an_earlier_run_left_at_any_white_level() {
        for (target, white) in [(GammaTarget::Gamma22, 203.0), (GammaTarget::Gamma24, 417.5)] {
            let (mut ctl, d1) = (controller(), display(1));
            let leftover = GammaRamp::hdr_correction(target, white, true);
            ctl.device.hardware.insert(d1.gdi_name.clone(), leftover);
            assert!(ctl.release_if_ours(&d1).unwrap(), "{target} @ {white}");
            assert!(ctl.device.on(&d1.gdi_name).is_identity());
            assert!(!ctl.owes_identity());
        }
    }

    #[test]
    fn leaves_a_ramp_that_is_not_a_correction_of_ours() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        assert!(!ctl.release_if_ours(&d1).unwrap());
        assert!(!ctl.release_if_ours(&d2).unwrap(), "identity already");
        assert_eq!(ctl.device.writes.len(), 0);
        assert_eq!(ctl.device.on(&d1.gdi_name), &theirs());

        ctl.device.unreadable = true;
        ctl.device.hardware.insert(d2.gdi_name.clone(), correction());
        assert!(ctl.release_if_ours(&d2).is_err(), "a ramp it cannot see is not cleared");
        assert_eq!(ctl.device.writes.len(), 0);
    }

    #[test]
    fn a_leftover_correction_that_will_not_clear_is_retried() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.ignore_writes = 1;
        assert!(matches!(ctl.release_if_ours(&d1), Err(RampError::Ignored(_))));
        assert!(ctl.is_releasing(&d1.id));
        ctl.verify_and_restore(at(0));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
    }

    #[test]
    fn clearing_leftovers_releases_our_own_ramp_whatever_its_shape() {
        let (mut ctl, d1) = (controller(), display(1));
        let ours = GammaRamp::from_lut(&[0.0, 0.8], false);
        ctl.set(&d1, Some(&ours)).unwrap();
        assert!(ctl.release_if_ours(&d1).unwrap(), "known to be ours, whatever its shape");
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn unreadable_displays_count_as_matching() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.unreadable = true;
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert_eq!(ctl.device.writes.len(), 1);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
    }

    #[test]
    fn a_ramp_the_display_ignores_is_not_reported_as_applied() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.ignore_writes = 100;
        ctl.set(&d1, Some(&correction())).unwrap();
        for second in 1..=60 {
            ctl.verify_and_restore(at(second));
        }
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert_eq!(ctl.applied(&d1.id), None, "still retrying");

        ctl.device.ignore_writes = 0;
        ctl.restart_retries();
        assert_eq!(ctl.verify_and_restore(at(61)), 1);
        assert_eq!(ctl.applied(&d1.id), Some(&correction()));
    }

    #[test]
    fn failed_write_leaves_display_unguarded() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        assert!(matches!(ctl.set(&d1, Some(&other)), Err(RampError::Write(_))));
        assert_eq!(ctl.applied(&d1.id), None);
    }

    #[test]
    fn failed_restore_is_not_counted() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.reject_writes = true;
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true), "still guarded, retried after a backoff");
    }

    #[test]
    fn follows_renames_and_forgets_removed_displays() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();

        let mut renamed = d1.clone();
        renamed.gdi_name = r"\\.\DISPLAY7".to_owned();
        ctl.update_displays(std::slice::from_ref(&renamed));
        assert_eq!(ctl.guarded.keys().collect::<Vec<_>>(), [&d1.id]);

        // The ramp is restored through the new name.
        assert_eq!(ctl.verify_and_restore(at(0)), 1);
        assert_eq!(ctl.device.on(&renamed.gdi_name), &correction());
    }

    #[test]
    fn release_all_restores_identity_everywhere() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();
        assert!(ctl.release_all().is_empty());
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(ctl.device.on(&d2.gdi_name).is_identity());
        assert!(ctl.guarded.is_empty());
    }

    #[test]
    fn release_all_reports_failures_and_retries_them_next_time() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        let failures = ctl.release_all();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, d1.id);
        assert!(ctl.guarded.is_empty());
        assert!(ctl.is_releasing(&d1.id));

        ctl.device.reject_writes = false;
        assert!(ctl.release_all().is_empty());
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
    }

    #[test]
    fn failed_reset_is_retried_until_it_sticks() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        assert!(ctl.set(&d1, None).is_err());
        assert_eq!(ctl.applied(&d1.id), None);
        assert!(ctl.is_releasing(&d1.id));

        // Still failing: nothing changes, and the old correction is never re-asserted.
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert!(ctl.is_releasing(&d1.id));

        ctl.device.reject_writes = false;
        ctl.verify_and_restore(at(0));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
        let writes = ctl.device.writes.len();
        ctl.verify_and_restore(at(0));
        assert_eq!(ctl.device.writes.len(), writes, "done once identity is on");
    }

    #[test]
    fn a_reset_that_does_not_show_is_retried_until_it_does() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // The driver accepts the identity write and its first retry, but keeps our ramp.
        ctl.device.ignore_writes = 2;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        assert!(ctl.is_releasing(&d1.id));
        assert!(ctl.owes_identity());

        ctl.verify_and_restore(at(0));
        assert!(ctl.is_releasing(&d1.id), "the retry did not show either");
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        ctl.verify_and_restore(at(1));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
    }

    #[test]
    fn a_reset_after_an_ignored_ramp_change_clears_the_older_ramp() {
        let (mut ctl, d1) = (controller(), display(1));
        let first = correction();
        let second = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        assert!(!first.matches(&second, RAMP_MATCH_TOLERANCE));
        ctl.set(&d1, Some(&first)).unwrap();
        // The change to 2.4 and the identity write after it are both ignored: 2.2 is still on.
        ctl.device.ignore_writes = 2;
        ctl.set(&d1, Some(&second)).unwrap();
        assert_eq!(ctl.device.on(&d1.gdi_name), &first);
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        assert!(ctl.is_releasing(&d1.id), "2.2 is not the ramp it was guarded with, but it is not identity");

        ctl.verify_and_restore(at(1));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn an_ignored_reset_of_a_correction_from_before_is_retried() {
        // A fresh run finds a correction on the display and the identity write is ignored.
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.ignore_writes = 1;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        ctl.verify_and_restore(at(1));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_reset_whose_readback_fails_is_retried() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // The identity write is ignored and read-back fails, so nothing says whether it took.
        ctl.device.ignore_writes = 1;
        ctl.device.unreadable = true;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Read(_))));
        assert!(ctl.is_releasing(&d1.id));
        ctl.verify_and_restore(at(1));
        assert!(ctl.is_releasing(&d1.id), "still cannot see identity");

        ctl.device.unreadable = false;
        ctl.verify_and_restore(at(2));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_reset_over_another_programs_ramp_is_retried_until_identity_shows() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // Another program loaded its ramp, and the identity write is dropped. Off means identity,
        // as it does when the write takes.
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        ctl.device.ignore_writes = 1;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        ctl.verify_and_restore(at(1));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
    }

    #[test]
    fn a_correction_left_by_ignored_resets_is_never_taken_for_a_transform() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // The read before the identity write fails, so the correction read back after it looks
        // like something the write did. Then the display ignores identity for a minute.
        ctl.device.failed_reads = 1;
        ctl.device.ignore_writes = usize::MAX;
        assert!(ctl.set(&d1, None).is_err());
        for second in 1..=60 {
            ctl.verify_and_restore(at(second));
            assert!(ctl.is_releasing(&d1.id), "at {second} s");
        }
        ctl.device.ignore_writes = 0;
        ctl.verify_and_restore(at(61));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
    }

    #[test]
    fn a_release_ends_on_a_driver_that_transforms_identity_too() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.transform = Some(|_| GammaRamp::uniform([0x8000; RAMP_SIZE]));
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        // Every identity write reads back as the same other ramp. Once one does TRANSFORM_SPAN
        // after the first check saw it, identity is what the driver makes of it.
        let releasing: Vec<bool> = (0..=11)
            .map(|second| {
                ctl.verify_and_restore(at(second));
                ctl.is_releasing(&d1.id)
            })
            .collect();
        assert_eq!(releasing, [[true; 10].as_slice(), &[false; 2]].concat());
        let writes = ctl.device.writes.len();
        ctl.verify_and_restore(at(12));
        assert_eq!(ctl.device.writes.len(), writes, "done");
    }

    #[test]
    fn a_release_on_a_driver_known_to_transform_takes_the_write_on_trust() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(|_| GammaRamp::uniform([0x8000; RAMP_SIZE]));
        ctl.set(&d1, Some(&correction())).unwrap();
        for second in 0..=14 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false));
        ctl.set(&d1, None).unwrap();
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_display_unplugged_while_owed_identity_is_not_retried() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.ignore_writes = usize::MAX;
        assert!(ctl.set(&d1, None).is_err());
        ctl.update_displays(&[]);
        assert!(!ctl.owes_identity());
        let writes = ctl.device.writes.len();
        for second in 0..=60 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.device.writes.len(), writes);
    }

    #[test]
    fn release_all_reports_a_reset_that_does_not_show() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.ignore_writes = 1;
        let failures = ctl.release_all();
        assert!(matches!(failures.as_slice(), [(id, RampError::Ignored(_))] if *id == d1.id));
        assert!(ctl.is_releasing(&d1.id));
        assert!(ctl.release_all().is_empty());
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn failed_reset_is_retried_at_shutdown() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        assert!(ctl.set(&d1, None).is_err());
        ctl.device.reject_writes = false;
        assert!(ctl.release_all().is_empty());
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn a_new_ramp_or_a_disconnect_ends_a_pending_reset() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        for d in [&d1, &d2] {
            ctl.set(d, Some(&correction())).unwrap();
        }
        ctl.device.reject_writes = true;
        assert!(ctl.set(&d1, None).is_err());
        assert!(ctl.set(&d2, None).is_err());
        ctl.device.reject_writes = false;

        // Display 1 is corrected again before a retry lands; display 2 is unplugged.
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.update_displays(std::slice::from_ref(&d1));
        assert!(!ctl.is_releasing(&d1.id) && !ctl.is_releasing(&d2.id));
        let writes = ctl.device.writes.len();
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert_eq!(ctl.device.writes.len(), writes);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn pending_reset_follows_a_rename() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        assert!(ctl.set(&d1, None).is_err());
        ctl.device.reject_writes = false;

        let mut renamed = d1.clone();
        renamed.gdi_name = r"\\.\DISPLAY7".to_owned();
        ctl.update_displays(std::slice::from_ref(&renamed));
        ctl.verify_and_restore(at(0));
        assert_eq!(ctl.device.writes.last().map(|(name, _)| name.as_str()), Some(renamed.gdi_name.as_str()));
        assert!(!ctl.is_releasing(&d1.id));
    }

    #[test]
    fn a_failed_ramp_change_still_leaves_identity_at_shutdown() {
        // 2.2 is on the display, the change to 2.4 is rejected, and the tray exits before retrying.
        let (mut ctl, d) = (controller(), display(1));
        ctl.set(&d, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        assert!(ctl.set(&d, Some(&other)).is_err());
        ctl.device.reject_writes = false;
        assert!(ctl.release_all().is_empty());
        assert_eq!(ctl.device.on(&d.gdi_name), &GammaRamp::IDENTITY);
    }

    #[test]
    fn a_failed_ramp_change_is_owed_identity_until_a_release_lands() {
        // The service goes away right after a rejected 2.2 -> 2.4 change: the outage release must
        // still find the display, and a rejected release keeps being retried by the heartbeat.
        let (mut ctl, d) = (controller(), display(1));
        assert!(!ctl.owes_identity());
        ctl.set(&d, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        assert!(ctl.set(&d, Some(&other)).is_err());
        assert!(ctl.owes_identity(), "unsettled, though no longer guarded");
        assert_eq!(ctl.release_all().len(), 1, "the release is rejected too");
        assert!(ctl.is_releasing(&d.id));
        ctl.device.reject_writes = false;
        ctl.verify_and_restore(at(0));
        assert_eq!(ctl.device.on(&d.gdi_name), &GammaRamp::IDENTITY);
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_failed_ramp_change_is_not_reasserted_but_its_retry_lands() {
        let (mut ctl, d) = (controller(), display(1));
        ctl.set(&d, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0, true);
        assert!(ctl.set(&d, Some(&other)).is_err());
        ctl.device.reject_writes = false;
        let writes = ctl.device.writes.len();
        assert_eq!(ctl.verify_and_restore(at(0)), 0);
        assert_eq!(ctl.device.writes.len(), writes, "neither ramp is re-asserted");
        ctl.set(&d, Some(&other)).unwrap();
        assert_eq!(ctl.device.on(&d.gdi_name), &other);
        assert_eq!(ctl.applied(&d.id), Some(&other));
    }
}
