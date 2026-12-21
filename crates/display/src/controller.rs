//! Keeping each display's correction on the hardware.
//!
//! Fullscreen-exclusive games, driver resets, display-mode changes and other gamma tools all
//! overwrite the hardware ramp without telling anyone. Like Gloam's ramp guard, the
//! [`GammaController`] remembers what it wrote to each display, and on every
//! [`verify_and_restore_unless`](GammaController::verify_and_restore_unless) it reads the ramp
//! back (which is cheap) and writes it again when it has drifted.
//!
//! A write the display does not take (a busy driver, a display still waking up) is written again
//! with a growing delay rather than given up on. Only a driver that turns the same ramp into the
//! same other ramp twice, seconds apart, is taken to transform ramps, and its displays are no
//! longer verified.
//!
//! Read-back cannot see everything: after a wake, an unlock or a display powering on, a driver
//! can drop the ramp while still reporting it. [`reassert`](GammaController::reassert) writes
//! every guarded ramp again for those moments, and until such a write goes through, read-back
//! does not settle whether it is still owed.
//!
//! Taking a correction off is guarded too. Once identity is asked for on a display, the display is
//! *releasing*: identity is written there again at every check
//! ([`verify_and_restore_unless`](GammaController::verify_and_restore_unless)) and at shutdown
//! ([`release_all`](GammaController::release_all)) until read-back shows that no ramp of ours is
//! left. Identity ends a release, and so does any other ramp that is not ours (another program's,
//! or what a driver that transforms ramps makes of identity): a release only has to take our
//! correction off. Ours are the ramp the display was guarded with, a correction read-back has
//! shown there since (an older one whose replacement was dropped, or one an earlier run left:
//! [`GammaRamp::is_hdr_correction`]), and part of the correction a fade was passing through (each
//! step is written with it: [`GammaController::pass`]) or, without a fade, of the ramp it was
//! guarded with. So a step left showing by a fade that was cut short is known for ours
//! ([`GammaRamp::shows_in_part`]). A write that fails, or that leaves a ramp of ours showing, is
//! written again, so a correction never outlives the decision to drop it.
//!
//! Two things read-back cannot settle end a release when they last through `TRANSFORM_SPAN` (ten
//! seconds) of checks, well past when a display that drops writes takes them again:
//!
//! - A step so late that it is within tolerance of identity, where a driver's rounding of identity
//!   may be too. What still shows after that long of identity writes is how this display shows
//!   identity, or another program's ramp, and neither is ours to keep writing over.
//! - A read-back that fails where a ramp of ours may show: such a display will never confirm
//!   anything, and identity has been written at every check by then. Where no ramp of ours is
//!   known, a write that went through ends the release at once.
//!
//! Otherwise only a new ramp or the display going away ends a release. A display whose new ramp
//! could not be written may still hold an older one of ours, so shutdown owes it identity as well.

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
/// [`verify_and_restore_unless`](Self::verify_and_restore_unless) re-asserts the ramp whenever the
/// hardware no longer holds it. A display set back to `None` is *releasing* until its release ends,
/// as the [module docs](crate::controller) describe. A display whose ramp write failed is
/// *unsettled*: nothing re-asserts it (the caller retries what it wants), but
/// [`release_all`](Self::release_all) restores identity on it.
///
/// Nothing is restored on drop, because writing hardware during unwinding is the wrong time
/// for side effects. Call [`release_all`](Self::release_all) on shutdown.
#[derive(Debug)]
pub struct GammaController<D = GdiRamps> {
    device: D,
    guarded: HashMap<DisplayId, Guard>,
    /// Displays that may still show a correction of ours after identity was asked for.
    releasing: HashMap<DisplayId, Owed>,
    /// Displays whose last ramp write failed: owed identity at shutdown.
    unsettled: HashMap<DisplayId, Owed>,
    /// Displays [`release_if_ours`](Self::release_if_ours) could not read: whether a correction of
    /// ours shows there is still to be seen, at the checks.
    unseen: HashMap<DisplayId, Unseen>,
    /// The GDI name each display was found to transform ramps at. A driver that transforms ramps
    /// keeps doing so, so the display is not verified when it is corrected again.
    transforming: HashMap<DisplayId, String>,
}

/// A display whose ramp could not be read to tell whether a correction of ours shows there, and
/// when to look again.
#[derive(Debug, Default)]
struct Unseen {
    gdi_name: String,
    /// Paces the looks, as a guard's rewrites are paced.
    retry: Retry,
}

/// A display that may still show a ramp of ours, and is owed identity.
#[derive(Debug)]
struct Owed {
    /// Where identity goes. It follows the display when the topology renames it.
    gdi_name: String,
    /// The ramp of ours it may show, if known: the one it was guarded with, or a correction
    /// read-back has shown there since. Comparing a read-back with it is cheap. Telling whether
    /// any other ramp is a correction ([`GammaRamp::is_hdr_correction`]) is not, so a release
    /// makes that test only on a ramp it has not matched before, and remembers a match here.
    ours: Option<GammaRamp>,
    /// The ramp `ours` was a step of, where a fade was passing through: the display may show
    /// another step of it. Without one, `ours` is the whole ramp.
    whole: Option<GammaRamp>,
    /// When a check first found a step within tolerance of identity, if every check since has.
    faint_since: Option<Instant>,
    /// When a check first failed to read the display back, if every check since has failed too.
    unread_since: Option<Instant>,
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
///
/// It is also how long a release goes on where read-back cannot end it (see the
/// [module docs](crate::controller)): a display caught mid mode change reads again well within it.
const TRANSFORM_SPAN: Duration = Duration::from_secs(10);

/// What the controller wrote to a display and still has to keep there.
#[derive(Debug)]
struct Guard {
    /// Where the ramp goes. It follows the display when the topology renames it.
    gdi_name: String,
    ramp: GammaRamp,
    /// The ramp `ramp` is a step of, while a fade passes through ([`GammaController::pass`]).
    whole: Option<GammaRamp>,
    /// Cleared once the same write reads back as the same other ramp twice, [`TRANSFORM_SPAN`]
    /// apart: the driver
    /// transforms ramps, and re-asserting a ramp that can never match would rewrite (and flash)
    /// the display on every check.
    verifiable: bool,
    /// Set while the last write of `ramp` did not show on read-back.
    retry: Option<Retry>,
    /// Set while `ramp` is owed a write whatever read-back shows: a rewrite
    /// [`reassert`](GammaController::reassert) asked for that has not gone through.
    forced: bool,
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
    /// Read-back shows the ramp, or cannot be read (which leaves nothing to doubt).
    Took,
    /// Read-back shows `after` instead. `changed`: that also differs from what the display showed
    /// before, so the write did something, just not what was asked. Otherwise it was ignored.
    Missed { after: Box<GammaRamp>, changed: bool },
}

impl Guard {
    fn new(gdi_name: &str, ramp: &GammaRamp, whole: Option<&GammaRamp>, verifiable: bool) -> Self {
        Self {
            gdi_name: gdi_name.to_owned(),
            ramp: ramp.clone(),
            whole: whole.cloned(),
            verifiable,
            retry: None,
            forced: false,
        }
    }

    /// What the display is owed once it is no longer guarded: identity, and until then a check
    /// for the ramp it may still show all or part of.
    fn into_owed(self) -> Owed {
        Owed { whole: self.whole, ..Owed::new(self.gdi_name, Some(self.ramp)) }
    }

    /// Whether a retry is waiting out its backoff at `now`.
    fn backing_off(&self, now: Instant) -> bool {
        self.retry.as_ref().is_some_and(|retry| retry.waiting(now))
    }

    /// Writes `self.ramp` again, and reads it back unless the driver transforms ramps. `before` is
    /// what the display showed just before, if known.
    fn rewrite<D: RampDevice>(&self, device: &mut D, before: Option<&GammaRamp>) -> Result<Echo, RampError> {
        if self.verifiable {
            write_checked(device, &self.gdi_name, &self.ramp, before)
        } else {
            device.write(&self.gdi_name, &self.ramp).map(|()| Echo::Took)
        }
    }

    /// Records what a write of `self.ramp` that went through did. A miss schedules another write:
    /// at the next check without `now`, else after a backoff from `now`. Returns whether the ramp
    /// showed. A driver found to transform ramps is noted in `transforming`.
    fn record(
        &mut self,
        id: &DisplayId,
        echo: Echo,
        now: Option<Instant>,
        transforming: &mut HashMap<DisplayId, String>,
    ) -> bool {
        self.forced = false;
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
                    transforming.insert(id.clone(), self.gdi_name.clone());
                    self.retry = None;
                    return false;
                }
            }
            // Identity is what a reset leaves, not what a driver makes of a correction: a display
            // that shows it has not taken the write, however long that lasts.
            transformed if changed => {
                let reset = after.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE);
                *transformed = (!reset).then_some(Sighting { ramp: *after, since: now });
            }
            _ => {}
        }
        retry.miss(now);
        debug!(display = %id, misses = retry.misses, changed, "gamma ramp did not show; retrying");
        false
    }

    /// Records a write that failed outright: try again after a backoff from `now`. A rewrite
    /// [`reassert`](GammaController::reassert) asked for stays owed whatever read-back shows.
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

    /// Whether the next try waits out its backoff at `now`.
    fn waiting(&self, now: Instant) -> bool {
        self.not_before.is_some_and(|not_before| now < not_before)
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
    let Ok(after) = device.read(gdi_name) else { return Ok(Echo::Took) };
    if after.matches(ramp, RAMP_MATCH_TOLERANCE) {
        return Ok(Echo::Took);
    }
    let changed = before.is_none_or(|before| !after.matches(before, RAMP_MATCH_TOLERANCE));
    Ok(Echo::Missed { after: Box::new(after), changed })
}

impl Owed {
    const fn new(gdi_name: String, ours: Option<GammaRamp>) -> Self {
        Self { gdi_name, ours, whole: None, faint_since: None, unread_since: None }
    }

    /// Writes identity and reads it back. `Ok` if that ends the release, by the rule in the
    /// [module docs](crate::controller). Otherwise the error says why not: the write failed,
    /// read-back shows a ramp of ours (the write was dropped: [`RampError::Ignored`]), or read-back
    /// failed while one may show ([`RampError::Read`]). A check passes `now`. Without it, no time
    /// counts toward [`TRANSFORM_SPAN`].
    fn restore<D: RampDevice>(
        &mut self,
        device: &mut D,
        id: &DisplayId,
        now: Option<Instant>,
    ) -> Result<(), RampError> {
        device.write(&self.gdi_name, &GammaRamp::IDENTITY)?;
        let after = match device.read(&self.gdi_name) {
            Ok(after) => after,
            Err(error) => return self.unread(id, error, now),
        };
        self.unread_since = None;
        // A fade that was cut short leaves one of its steps: of the ramp that was fading, or of
        // the one last written, whose fade on may not have landed either.
        let whole = self.whole.as_ref().or(self.ours.as_ref());
        let step = whole.is_some_and(|whole| whole.shows_in_part(&after, RAMP_MATCH_TOLERANCE));
        if after.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE) {
            // A late step is this near identity, and so may identity be as this driver shows it.
            return if step && self.faint_step_is_owed(now) {
                Err(RampError::Ignored(self.gdi_name.clone()))
            } else {
                Ok(())
            };
        }
        self.faint_since = None;
        if !step && !self.ours.as_ref().is_some_and(|ours| after.matches(ours, RAMP_MATCH_TOLERANCE)) {
            if !after.is_hdr_correction(RAMP_MATCH_TOLERANCE) {
                debug!(display = %id, ramp = ?after, "gamma ramp after identity is not a correction of ours; done");
                return Ok(());
            }
            self.ours = Some(after);
        }
        Err(RampError::Ignored(self.gdi_name.clone()))
    }

    /// Whether a step within tolerance of identity still keeps the release owed: until checks
    /// have found one for [`TRANSFORM_SPAN`]. Without `now` there is no telling how long it has
    /// been, so it is owed.
    fn faint_step_is_owed(&mut self, now: Option<Instant>) -> bool {
        let Some(now) = now else { return true };
        let since = *self.faint_since.get_or_insert(now);
        now.saturating_duration_since(since) < TRANSFORM_SPAN
    }

    /// Decides a release whose read-back failed with `error`: still owed while a ramp of ours may
    /// be showing, until no check has read the display for [`TRANSFORM_SPAN`]. Where no ramp of
    /// ours is known, a write that went through is all there is to go on.
    fn unread(&mut self, id: &DisplayId, error: RampError, now: Option<Instant>) -> Result<(), RampError> {
        if self.ours.is_none() {
            return Ok(());
        }
        let Some(now) = now else { return Err(error) };
        let since = *self.unread_since.get_or_insert(now);
        if now.saturating_duration_since(since) < TRANSFORM_SPAN {
            return Err(error);
        }
        warn!(
            display = %id,
            %error,
            span = ?TRANSFORM_SPAN,
            "gamma ramp has not read back at any check for this long; taking the identity writes on trust"
        );
        Ok(())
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
        Self {
            device,
            guarded: HashMap::new(),
            releasing: HashMap::new(),
            unsettled: HashMap::new(),
            unseen: HashMap::new(),
            transforming: HashMap::new(),
        }
    }

    /// Puts `ramp` on `display` and guards it, or with `None`, restores the identity ramp and
    /// stops guarding.
    ///
    /// Setting the ramp a display is already guarded with does not write again: a drift since
    /// then is [`verify_and_restore_unless`](Self::verify_and_restore_unless)'s job. `None` always
    /// writes identity, even to a display this controller never touched, so a ramp left behind by a
    /// crashed run is cleared too. Identity also discards any calibration ramp another tool
    /// loaded, so only call this for displays you manage.
    ///
    /// A ramp is read back after it is written, along with what the display showed before, so a
    /// write that does not show is retried at the next check and a driver that transforms ramps
    /// is recognized (see [`verify_and_restore_unless`](Self::verify_and_restore_unless)).
    ///
    /// If writing a ramp fails, the display is left unguarded and unsettled. Its state is unknown,
    /// and re-asserting a ramp the caller has moved on from would be wrong, but it may still hold
    /// an earlier ramp of ours, so [`release_all`](Self::release_all) restores identity on it.
    ///
    /// Identity is read back too. Until that ends the release (see the
    /// [module docs](crate::controller)), the display is releasing and the error says why
    /// ([`RampError::Ignored`] while a ramp of ours shows). Asking for identity again meanwhile
    /// writes it again, and carries on the same release rather than starting another.
    pub fn set(&mut self, display: &Display, ramp: Option<&GammaRamp>) -> Result<(), RampError> {
        // (Bound up front: tracing's macros import a `display` function that would shadow it.)
        let Display { id, gdi_name, .. } = display;

        let Some(ramp) = ramp else {
            debug!(display = %id, %gdi_name, "restoring identity ramp");
            let owed = self.take_owed(id, gdi_name);
            return self.release(id, owed);
        };

        if let Some(guard) = self.guarded.get(id)
            && guard.ramp == *ramp
            && guard.gdi_name == *gdi_name
        {
            return Ok(());
        }
        self.write_guarded(id, gdi_name, ramp)
    }

    /// Guards `ramp` on `display` without writing it: a correction of ours shows there already
    /// (one an earlier run left, say), and is from now on kept there and owed identity like any
    /// ramp this controller wrote.
    pub fn adopt(&mut self, display: &Display, ramp: &GammaRamp) {
        let Display { id, gdi_name, .. } = display;
        self.take_owed(id, gdi_name);
        let guard = Guard::new(gdi_name, ramp, None, self.verifiable(id, gdi_name));
        self.guarded.insert(id.clone(), guard);
    }

    /// Whether what is written to `id` at `gdi_name` is read back: unless its driver was found to
    /// transform ramps there. One that does keeps doing so.
    fn verifiable(&self, id: &DisplayId, gdi_name: &str) -> bool {
        self.transforming.get(id).is_none_or(|name| name != gdi_name)
    }

    /// Restores identity on `display` if it shows a correction [`GammaRamp::hdr_correction`]
    /// builds ([`GammaRamp::is_hdr_correction`]), whoever wrote it: a run that crashed or was
    /// killed leaves its correction behind. Any other ramp (another program's calibration, say) is
    /// left alone, and so is what a run killed part of the way through a fade leaves: with nothing
    /// to say which correction it was a step of, it cannot be told from another program's curve. A
    /// display this controller wrote to is released as [`set`](Self::set) with `None` releases it.
    /// Returns whether identity was written.
    ///
    /// If identity does not take, the display is releasing, as after `set`. If the display cannot
    /// be read, it is looked at again at the checks
    /// ([`verify_and_restore_unless`](Self::verify_and_restore_unless)), with a growing delay, until
    /// it can be, or something else is written there or asked of it first.
    pub fn release_if_ours(&mut self, display: &Display) -> Result<bool, RampError> {
        let Display { id, gdi_name, .. } = display;
        if self.guarded.contains_key(id) || self.releasing.contains_key(id) || self.unsettled.contains_key(id)
        {
            return self.set(display, None).map(|()| true);
        }
        let current = match self.device.read(gdi_name) {
            Ok(current) => current,
            Err(error) => {
                gdi_name.clone_into(&mut self.unseen.entry(id.clone()).or_default().gdi_name);
                return Err(error);
            }
        };
        self.unseen.remove(id);
        self.release_correction(id, gdi_name, &current)
    }

    /// Restores identity on `id` if `current`, just read from it, is a correction of ours, as
    /// [`release_if_ours`](Self::release_if_ours) does.
    fn release_correction(
        &mut self,
        id: &DisplayId,
        gdi_name: &str,
        current: &GammaRamp,
    ) -> Result<bool, RampError> {
        if current.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE) {
            return Ok(false);
        }
        if !current.is_hdr_correction(RAMP_MATCH_TOLERANCE) {
            debug!(display = %id, ramp = ?current, "gamma ramp is not a correction of ours; leaving it");
            return Ok(false);
        }
        info!(display = %id, %gdi_name, "clearing a gamma correction an earlier run left behind");
        self.release(id, Owed::new(gdi_name.to_owned(), Some(current.clone()))).map(|()| true)
    }

    /// Looks again at each display [`release_if_ours`](Self::release_if_ours) could not read, once
    /// its wait is over: [`RETRY_FIRST`] after the first check that cannot read it either, doubling
    /// with each further one up to [`RETRY_MAX`].
    fn look_again(&mut self, now: Instant) {
        let mut seen = Vec::new();
        for (id, unseen) in &mut self.unseen {
            if unseen.retry.waiting(now) {
                continue;
            }
            match self.device.read(&unseen.gdi_name) {
                Ok(current) => seen.push((id.clone(), unseen.gdi_name.clone(), current)),
                Err(error) => {
                    unseen.retry.miss(Some(now));
                    debug!(display = %id, %error, "still cannot read the gamma ramp to look for a leftover");
                }
            }
        }
        for (id, gdi_name, current) in seen {
            self.unseen.remove(&id);
            // One that does not take is releasing, and retried as any other.
            if let Err(error) = self.release_correction(&id, &gdi_name, &current) {
                debug!(display = %id, %error, "a leftover correction has not come off yet; retrying");
            }
        }
    }

    /// Writes identity for `owed` on `id`, which is releasing if that does not settle it.
    fn release(&mut self, id: &DisplayId, mut owed: Owed) -> Result<(), RampError> {
        let result = owed.restore(&mut self.device, id, None);
        if result.is_err() {
            self.releasing.insert(id.clone(), owed);
        }
        result
    }

    /// Writes `ramp` to `id` and guards it, or leaves `id` unsettled if the write fails.
    fn write_guarded(&mut self, id: &DisplayId, gdi_name: &str, ramp: &GammaRamp) -> Result<(), RampError> {
        let mut guard = Guard::new(gdi_name, ramp, None, self.verifiable(id, gdi_name));
        let earlier = self.take_owed(id, gdi_name);
        let before = if guard.verifiable { self.device.read(gdi_name).ok() } else { None };
        let echo = match guard.rewrite(&mut self.device, before.as_ref()) {
            Ok(echo) => echo,
            Err(error) => {
                self.unsettled.insert(id.clone(), earlier);
                return Err(error);
            }
        };
        debug!(display = %id, %gdi_name, ?ramp, "applied gamma ramp");
        guard.record(id, echo, None, &mut self.transforming);
        self.guarded.insert(id.clone(), guard);
        Ok(())
    }

    /// [`verify_and_restore_unless`](Self::verify_and_restore_unless), holding no display.
    #[cfg(test)]
    fn verify_and_restore(&mut self, now: Instant) -> usize {
        self.verify_and_restore_unless(now, |_| false)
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
    /// It also writes identity again on every releasing display (see the
    /// [module docs](crate::controller)), and looks again at a display
    /// [`release_if_ours`](Self::release_if_ours) could not read.
    ///
    /// A display `held` names is left as it is found: its ramp is neither read nor put back this
    /// time. For a caller that knows a replaced ramp should stay replaced there for now (the display
    /// is about to lose its correction, or may be switching modes). Taking a correction off is never
    /// held: identity is still written on every releasing display.
    pub fn verify_and_restore_unless(&mut self, now: Instant, held: impl Fn(&DisplayId) -> bool) -> usize {
        self.retry_releases(now);
        self.look_again(now);
        let mut restored = 0;
        let owed = |id: &DisplayId, guard: &Guard| (guard.verifiable || guard.forced) && !held(id);
        for (id, guard) in self.guarded.iter_mut().filter(|(id, guard)| owed(id, guard)) {
            if guard.backing_off(now) {
                continue;
            }
            let current = match self.device.read(&guard.gdi_name) {
                Ok(current) => Some(current),
                // A rewrite `reassert` asked for does not need read-back to go ahead.
                Err(_) if guard.forced => None,
                Err(error) => {
                    debug!(display = %id, %error, "cannot read gamma ramp back; not guarding it this time");
                    continue;
                }
            };
            if !guard.forced
                && let Some(current) = &current
            {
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
            }
            match guard.rewrite(&mut self.device, current.as_ref()) {
                Ok(echo) => {
                    if guard.record(id, echo, Some(now), &mut self.transforming) {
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
    /// the one written before, so [`verify_and_restore_unless`](Self::verify_and_restore_unless)
    /// would never notice. A rewrite that does not show is retried like one from it, paced from
    /// `now`. Returns how many rewrites showed on read-back.
    ///
    /// A display `held` names is not written now (as with
    /// [`verify_and_restore_unless`](Self::verify_and_restore_unless)). It, and one whose write
    /// fails, is written at the first check where it is not held, whatever read-back says then.
    ///
    /// The caller starts the retry pacing over first ([`restart_retries`](Self::restart_retries)):
    /// these are the moments writes start to take again.
    pub fn reassert(&mut self, now: Instant, held: impl Fn(&DisplayId) -> bool) -> usize {
        let mut shown = 0;
        for (id, guard) in &mut self.guarded {
            guard.forced = true;
            if held(id) {
                continue;
            }
            let before = if guard.verifiable { self.device.read(&guard.gdi_name).ok() } else { None };
            match guard.rewrite(&mut self.device, before.as_ref()) {
                Ok(echo) => {
                    debug!(display = %id, gdi_name = %guard.gdi_name, "re-asserted gamma ramp");
                    if guard.record(id, echo, Some(now), &mut self.transforming) {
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

    /// Starts the pacing of every guarded display's pending rewrite, and of every leftover look,
    /// over: the next check tries again, and a miss waits [`RETRY_FIRST`] again rather than up to
    /// [`RETRY_MAX`]. Call this once display events settle, when a display that ignored writes or
    /// reads may take them again.
    pub fn restart_retries(&mut self) {
        let guards = self.guarded.values_mut().filter_map(|guard| guard.retry.as_mut());
        for retry in guards.chain(self.unseen.values_mut().map(|unseen| &mut unseen.retry)) {
            retry.restart();
        }
    }

    /// Writes identity again on every releasing display, and stops where that ends the release.
    /// Unlike a guard's rewrite, this is not paced: a correction left over HDR content is the worst
    /// this controller can do, and an identity write never makes a display show anything worse.
    fn retry_releases(&mut self, now: Instant) {
        self.releasing.retain(|id, owed| match owed.restore(&mut self.device, id, Some(now)) {
            Ok(()) => {
                info!(display = %id, gdi_name = %owed.gdi_name, "restored identity ramp after an earlier failure");
                false
            }
            Err(error) => {
                debug!(display = %id, %error, "identity ramp has not taken yet; retrying");
                true
            }
        });
    }

    /// Takes `id` out of the guarded, releasing and unsettled displays, and returns what it is
    /// owed: identity at `gdi_name`, and what is known of the ramp of ours it may still show. A
    /// pending release carries over whole, so asking for identity again does not start it over.
    /// A look for a leftover there is called off: what is asked now supersedes it.
    fn take_owed(&mut self, id: &DisplayId, gdi_name: &str) -> Owed {
        self.unseen.remove(id);
        let guarded = self.guarded.remove(id).map(Guard::into_owed);
        let pending = self.releasing.remove(id).or(self.unsettled.remove(id));
        let mut owed = guarded.or(pending).unwrap_or_else(|| Owed::new(String::new(), None));
        gdi_name.clone_into(&mut owed.gdi_name);
        owed
    }

    /// Reconciles the guarded, releasing and unsettled displays, and those still to be looked at
    /// for a leftover, with a fresh enumeration after a topology change. Displays that are gone are
    /// forgotten, so nothing is written to a display that is no longer there, and those whose GDI
    /// name changed are followed to the new name, with read-back verification re-enabled since the
    /// driver path may differ.
    pub fn update_displays(&mut self, displays: &[Display]) {
        let present = |id: &DisplayId| displays.iter().find(|candidate| candidate.id == *id);
        self.transforming
            .retain(|id, gdi_name| present(id).is_some_and(|current| current.gdi_name == *gdi_name));
        self.guarded.retain(|id, guard| {
            let Some(current) = displays.iter().find(|candidate| candidate.id == *id) else {
                debug!(display = %id, "display is gone; no longer guarding it");
                return false;
            };
            if current.gdi_name != guard.gdi_name {
                debug!(display = %id, from = %guard.gdi_name, to = %current.gdi_name, "display was renamed");
                guard.gdi_name.clone_from(&current.gdi_name);
                guard.verifiable = true;
                guard.retry = None;
            }
            true
        });
        let follow = |id: &DisplayId, owed: &mut Owed| {
            let Some(current) = displays.iter().find(|candidate| candidate.id == *id) else {
                debug!(display = %id, "display is gone; no longer restoring it");
                return false;
            };
            owed.gdi_name.clone_from(&current.gdi_name);
            true
        };
        self.releasing.retain(follow);
        self.unsettled.retain(follow);
        self.unseen.retain(|id, unseen| {
            present(id).map(|current| unseen.gdi_name.clone_from(&current.gdi_name)).is_some()
        });
    }

    /// Restores identity on every guarded, releasing or unsettled display and stops guarding all
    /// of them. Call this on shutdown. Returns the displays whose release has not ended, each with
    /// why. They stay releasing, so [`verify_and_restore_unless`](Self::verify_and_restore_unless)
    /// and calling this again write identity there again.
    pub fn release_all(&mut self) -> Vec<(DisplayId, RampError)> {
        let owed: Vec<(DisplayId, Owed)> = self
            .guarded
            .drain()
            .map(|(id, guard)| (id, guard.into_owed()))
            .chain(self.releasing.drain())
            .chain(self.unsettled.drain())
            .collect();
        let mut failures = Vec::new();
        for (id, mut owed) in owed {
            match owed.restore(&mut self.device, &id, None) {
                Ok(()) => debug!(display = %id, "restored identity ramp"),
                Err(error) => {
                    warn!(display = %id, %error, "could not restore identity ramp");
                    self.releasing.insert(id.clone(), owed);
                    failures.push((id, error));
                }
            }
        }
        failures
    }

    /// [`release_all`](Self::release_all), and then [`release_if_ours`](Self::release_if_ours) on
    /// each of `displays` this controller owes nothing: a correction of ours that an earlier run
    /// left there comes off too, and any other ramp stays. Returns the displays whose release has
    /// not ended, or that could not be read to tell whether they show a correction, each once.
    /// Those owed identity stay releasing.
    pub fn release_all_and_leftovers<'a>(
        &mut self,
        displays: impl IntoIterator<Item = &'a Display>,
    ) -> Vec<(DisplayId, RampError)> {
        let mut failures = self.release_all();
        for display in displays {
            // Owed already, and reported above.
            if self.releasing.contains_key(&display.id) {
                continue;
            }
            if let Err(error) = self.release_if_ours(display) {
                failures.push((display.id.clone(), error));
            }
        }
        failures
    }

    /// Whether `display` shows `ramp` right now, within [`RAMP_MATCH_TOLERANCE`], whoever wrote
    /// it. A display that cannot be read does not.
    pub fn shows(&mut self, display: &Display, ramp: &GammaRamp) -> bool {
        self.device.read(&display.gdi_name).is_ok_and(|shown| shown.matches(ramp, RAMP_MATCH_TOLERANCE))
    }

    /// Whether `display` still shows the ramp it is guarded with, within [`RAMP_MATCH_TOLERANCE`]:
    /// `Ok(Some(false))` once something else has replaced it (Windows resets the ramp under a game
    /// that takes the display), or while a write of it has yet to show, a rewrite
    /// [`reassert`](Self::reassert) asked for among them: read-back cannot tell then. `Ok(None)`
    /// where nothing is guarded, and an error where the display cannot be read.
    ///
    /// A driver that changes ramps on the way in never reads back what was written. There the
    /// display holds its ramp unless it reads back as identity: that is what a reset leaves, and
    /// never what such a driver makes of a ramp.
    pub fn holds(&mut self, display: &Display) -> Result<Option<bool>, RampError> {
        let Some(guard) = self.guarded.get(&display.id) else { return Ok(None) };
        if guard.forced {
            return Ok(Some(false));
        }
        let shown = self.device.read(&display.gdi_name)?;
        Ok(Some(if guard.verifiable {
            shown.matches(&guard.ramp, RAMP_MATCH_TOLERANCE)
        } else {
            !shown.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE)
        }))
    }

    /// Puts `ramp` on `display` as one step of a fade between identity and `whole`, and guards it.
    /// Unlike [`set`](Self::set), nothing is read before or after: the next step, or the `set`
    /// that ends a fade, follows within moments, and a fade is some forty of these.
    ///
    /// A display can drop writes part of the way through, the identity that ends the fade among
    /// them, and then shows a step that was written earlier. `whole` is what tells that step from
    /// another program's ramp when the display is released ([`GammaRamp::shows_in_part`]).
    ///
    /// If the write fails, the display is left unguarded and unsettled, as after `set`.
    pub fn pass(&mut self, display: &Display, ramp: &GammaRamp, whole: &GammaRamp) -> Result<(), RampError> {
        let Display { id, gdi_name, .. } = display;
        let guard = Guard::new(gdi_name, ramp, Some(whole), self.verifiable(id, gdi_name));
        let earlier = self.take_owed(id, gdi_name);
        if let Err(error) = self.device.write(gdi_name, ramp) {
            self.unsettled.insert(id.clone(), earlier);
            return Err(error);
        }
        self.guarded.insert(id.clone(), guard);
        Ok(())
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

    /// Whether `id` is owed an identity ramp that has not taken yet. Its hardware most likely
    /// still holds a correction of ours.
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
        GammaRamp::hdr_correction(GammaTarget::Gamma22, 203.0)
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

        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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
    fn a_held_display_is_left_as_found_and_a_correction_coming_off_is_still_retried() {
        let (mut ctl, d1, d2, d3) = (controller(), display(1), display(2), display(3));
        for display in [&d1, &d2, &d3] {
            ctl.set(display, Some(&correction())).unwrap();
        }
        // Display 3's correction will not come off yet.
        ctl.device.reject_writes = true;
        assert!(ctl.set(&d3, None).is_err());
        ctl.device.reject_writes = false;
        // Displays 1 and 2 are reset to identity.
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.hardware.insert(d2.gdi_name.clone(), GammaRamp::IDENTITY);

        // Every display held: nothing is put back, but the correction that would not come off does.
        assert_eq!(ctl.verify_and_restore_unless(at(0), |_| true), 0);
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(ctl.device.on(&d2.gdi_name).is_identity());
        assert!(ctl.device.on(&d3.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d3.id));

        // Display 1 held alone: display 2 does not wait for it.
        assert_eq!(ctl.verify_and_restore_unless(at(0), |id| *id == d1.id), 1);
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert_eq!(ctl.device.on(&d2.gdi_name), &correction());

        // No longer held: put back like any other.
        assert_eq!(ctl.verify_and_restore(at(0)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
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
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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

        assert_eq!(ctl.reassert(at(1), |_| false), 2);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        assert_eq!(ctl.device.on(&d2.gdi_name), &correction());
        assert_eq!(ctl.device.writes.len(), 4);
    }

    #[test]
    fn a_failed_wake_rewrite_is_retried_whatever_read_back_says() {
        // Back from sleep, the driver reset the ramp but still reports ours, and refuses the
        // rewrite. Read-back cannot tell the display needs it, so the retry must not ask it.
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.stale_reads = true;
        ctl.device.reject_writes = true;
        assert_eq!(ctl.reassert(at(0), |_| false), 0);
        ctl.device.reject_writes = false;
        assert_eq!(ctl.verify_and_restore(at(0)), 0, "backing off");
        assert_eq!(ctl.verify_and_restore(at(1)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
        // Once written, read-back is trusted again.
        let writes = ctl.device.writes.len();
        for second in 2..=60 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.device.writes.len(), writes);
    }

    #[test]
    fn a_wake_rewrite_waits_while_the_display_is_held() {
        // Back from sleep, both drivers reset the ramp but still report ours. Display 1 is
        // mid-fade, so its ramp is not put back yet, but read-back still cannot tell it is owed.
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.set(&d2, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.hardware.insert(d2.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.stale_reads = true;
        let held = |id: &DisplayId| *id == d1.id;
        assert_eq!(ctl.reassert(at(0), held), 1);
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert_eq!(ctl.device.on(&d2.gdi_name), &correction());
        ctl.verify_and_restore_unless(at(1), held);
        assert!(ctl.device.on(&d1.gdi_name).is_identity());

        assert_eq!(ctl.verify_and_restore(at(2)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn a_wake_rewrite_waits_while_held_on_a_driver_that_transforms_ramps() {
        // Read-back is never checked on such a driver, so only the wake's rewrite puts it back.
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(flatten);
        ctl.set(&d1, Some(&correction())).unwrap();
        for second in 0..20 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false));
        let writes = ctl.device.writes.len();
        assert_eq!(ctl.reassert(at(30), |_| true), 0);
        ctl.verify_and_restore_unless(at(31), |_| true);
        assert_eq!(ctl.device.writes.len(), writes);

        assert_eq!(ctl.verify_and_restore(at(32)), 1);
        assert_eq!(ctl.device.writes.len(), writes + 1);
        ctl.verify_and_restore(at(33));
        assert_eq!(ctl.device.writes.len(), writes + 1, "written once");
    }

    #[test]
    fn a_reassert_the_display_ignores_is_retried() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        ctl.device.ignore_writes = 1;
        assert_eq!(ctl.reassert(at(0), |_| false), 0);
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
    fn a_reassert_after_the_retry_pacing_starts_over_is_retried_a_second_later() {
        let (mut ctl, d1) = (controller(), display(1));
        ignored_for_half_a_minute(&mut ctl, &d1);
        // After a wake the pacing starts over before the rewrite. The wake's rewrite is ignored
        // too, but the display takes the retry a second later.
        ctl.restart_retries();
        ctl.device.ignore_writes = 1;
        assert_eq!(ctl.reassert(at(33), |_| false), 0);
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
        ctl.restart_retries();
        ctl.device.ignore_writes = 1;
        assert_eq!(ctl.reassert(at(100), |_| false), 0);
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
        assert_eq!(ctl.verify_and_restore(at(101)), 1);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    /// Another program's ramp: a calibration curve, nothing like ours.
    fn theirs() -> GammaRamp {
        GammaRamp::from_lut(&[0.02, 0.95])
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
            let leftover = GammaRamp::hdr_correction(target, white);
            ctl.device.hardware.insert(d1.gdi_name.clone(), leftover);
            assert!(ctl.release_if_ours(&d1).unwrap(), "{target} @ {white}");
            assert!(ctl.device.on(&d1.gdi_name).is_identity());
            assert!(!ctl.owes_identity());
        }
    }

    #[test]
    fn leaves_a_faint_curve_that_darkens_only_the_shadows() {
        // Another program's fix for a display that shows near-black too bright looks much like a
        // late step of a fade. With nothing to say it is a step of ours, it stays.
        let (mut ctl, d1) = (controller(), display(1));
        let theirs = GammaRamp::IDENTITY.blend(&GammaRamp::hdr_correction(GammaTarget::Gamma24, 80.0), 0.1);
        assert!(!theirs.matches(&GammaRamp::IDENTITY, 64));
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs.clone());
        assert!(!ctl.release_if_ours(&d1).unwrap());
        assert_eq!(ctl.device.on(&d1.gdi_name), &theirs);
        assert!(ctl.device.writes.is_empty() && !ctl.owes_identity());
    }

    /// The step of a fade of [`correction`] that shows `share` of it.
    fn step(share: f64) -> GammaRamp {
        GammaRamp::IDENTITY.blend(&correction(), share)
    }

    #[test]
    fn a_fade_step_that_outlives_a_dropped_identity_write_is_still_owed() {
        // A fade on its way off: the display took the step half way, then dropped the later steps
        // and the identity that ends the fade. What shows is no ramp this controller wrote last.
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.pass(&d1, &step(0.5), &correction()).unwrap();
        ctl.device.ignore_writes = 2;
        ctl.pass(&d1, &step(0.3), &correction()).unwrap();
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        assert!(ctl.is_releasing(&d1.id), "half a correction still shows");

        ctl.verify_and_restore(at(0));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_late_fade_step_that_outlives_a_dropped_identity_write_is_still_owed() {
        // The same near the end of a fade, where what is left is within tolerance of identity.
        let (mut ctl, d1) = (controller(), display(1));
        assert!(step(0.1).matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.pass(&d1, &step(0.1), &correction()).unwrap();
        ctl.device.ignore_writes = 1;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        assert!(ctl.is_releasing(&d1.id));

        ctl.verify_and_restore(at(0));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_fade_step_is_still_owed_at_shutdown_and_while_writes_stay_dropped() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.pass(&d1, &step(0.6), &correction()).unwrap();
        ctl.device.ignore_writes = 4;
        ctl.pass(&d1, &step(0.7), &correction()).unwrap();
        assert_eq!(ctl.release_all().len(), 1, "the step that shows is reported");
        // Each check writes identity again, and none takes the step for another program's ramp.
        ctl.verify_and_restore(at(0));
        ctl.verify_and_restore(at(1));
        assert!(ctl.is_releasing(&d1.id));
        assert_eq!(ctl.device.on(&d1.gdi_name), &step(0.6));
        ctl.verify_and_restore(at(2));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    /// A driver that keeps `BITS` bits per entry: nothing reads back quite as it was written.
    fn kept_bits<const BITS: u32>(ramp: &GammaRamp) -> GammaRamp {
        let mut kept = ramp.clone();
        for word in kept.red.iter_mut().chain(&mut kept.green).chain(&mut kept.blue) {
            *word &= u16::MAX << (16 - BITS);
        }
        kept
    }

    #[test]
    fn a_fade_step_is_still_owed_on_a_driver_that_rounds() {
        // Nothing reads back as written, so a shallow step is not told from identity by its shape.
        // The step last asked for is known as it was written, an earlier and deeper one by shape.
        for (shown, dropped) in [(0.2, None), (0.5, Some(0.3))] {
            let (mut ctl, d1) = (controller(), display(1));
            ctl.device.transform = Some(kept_bits::<8>);
            ctl.set(&d1, Some(&correction())).unwrap();
            ctl.pass(&d1, &step(shown), &correction()).unwrap();
            if let Some(dropped) = dropped {
                ctl.device.ignore_writes = 1;
                ctl.pass(&d1, &step(dropped), &correction()).unwrap();
            }
            ctl.device.ignore_writes = 1;
            assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))), "{shown}");

            ctl.verify_and_restore(at(0));
            assert_eq!(ctl.device.on(&d1.gdi_name), &kept_bits::<8>(&GammaRamp::IDENTITY));
            assert!(!ctl.owes_identity(), "identity as the driver rounds it");
        }
    }

    /// A driver that shows every ramp a little darker in the shadows: identity comes out as a
    /// late step of a fade of [`correction`] would.
    fn darker_shadows(ramp: &GammaRamp) -> GammaRamp {
        let (trace, mut shown) = (step(0.05), ramp.clone());
        for (shown, trace) in
            [(&mut shown.red, &trace.red), (&mut shown.green, &trace.green), (&mut shown.blue, &trace.blue)]
        {
            for ((word, &trace), &identity) in shown.iter_mut().zip(trace).zip(&GammaRamp::IDENTITY.red) {
                *word = word.saturating_sub(identity.saturating_sub(trace));
            }
        }
        shown
    }

    #[test]
    fn identity_that_reads_back_like_a_late_step_ends_a_release_after_a_while() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(darker_shadows);
        ctl.set(&d1, Some(&correction())).unwrap();
        assert!(correction().shows_in_part(&darker_shadows(&GammaRamp::IDENTITY), RAMP_MATCH_TOLERANCE));
        // For a while it is taken for a step the display has yet to let go of.
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        ctl.verify_and_restore(at(0));
        ctl.verify_and_restore(at(9));
        assert!(ctl.is_releasing(&d1.id));
        // Then for how this display shows identity.
        ctl.verify_and_restore(at(10));
        assert!(!ctl.owes_identity());
        let writes = ctl.device.writes.len();
        ctl.verify_and_restore(at(11));
        assert_eq!(ctl.device.writes.len(), writes, "nothing more is written");
    }

    #[test]
    fn identity_as_a_driver_rounds_it_ends_a_release() {
        for transform in [kept_bits::<8>, kept_bits::<10>] {
            let (mut ctl, d1) = (controller(), display(1));
            ctl.device.transform = Some(transform);
            ctl.set(&d1, Some(&correction())).unwrap();
            ctl.pass(&d1, &step(0.1), &correction()).unwrap();
            ctl.set(&d1, None).unwrap();
            assert!(!ctl.device.on(&d1.gdi_name).is_identity(), "rounded");
            assert!(!ctl.owes_identity());
        }
    }

    #[test]
    fn another_ramp_left_after_a_fade_ends_the_release() {
        // Something else replaced the step while the identity write was dropped: a slight gamma
        // adjustment, within tolerance of identity as a late step is. It is not ours to fight.
        let (mut ctl, d1) = (controller(), display(1));
        let theirs = GammaRamp::from_lut(&[0.0, 0.25, 0.5, 0.75, 1.0].map(|x: f64| x.powf(1.01)));
        assert!(!theirs.is_identity() && theirs.matches(&GammaRamp::IDENTITY, RAMP_MATCH_TOLERANCE));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.pass(&d1, &step(0.1), &correction()).unwrap();
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs.clone());
        ctl.device.ignore_writes = 1;
        ctl.set(&d1, None).unwrap();
        assert_eq!(ctl.device.on(&d1.gdi_name), &theirs);
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn says_whether_a_display_still_holds_its_ramp() {
        let (mut ctl, d1) = (controller(), display(1));
        assert_eq!(ctl.holds(&d1).unwrap(), None, "nothing is guarded there");
        ctl.set(&d1, Some(&correction())).unwrap();
        assert_eq!(ctl.holds(&d1).unwrap(), Some(true));
        // Windows resets the ramp under a game that takes the display.
        ctl.device.hardware.insert(d1.gdi_name.clone(), GammaRamp::IDENTITY);
        assert_eq!(ctl.holds(&d1).unwrap(), Some(false));
        // A driver that changes ramps on the way in: a reset shows there too, and nothing else.
        ctl.guarded.get_mut(&d1.id).unwrap().verifiable = false;
        assert_eq!(ctl.holds(&d1).unwrap(), Some(false));
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        assert_eq!(ctl.holds(&d1).unwrap(), Some(true));
        ctl.device.unreadable = true;
        assert!(ctl.holds(&d1).is_err(), "a display that cannot be read");
        assert_eq!(ctl.device.writes.len(), 1, "asking writes nothing");
    }

    #[test]
    fn a_step_is_written_and_guarded_without_reading_the_display() {
        let (mut ctl, d1) = (controller(), display(1));
        let halfway = GammaRamp::IDENTITY.blend(&correction(), 0.5);
        ctl.device.unreadable = true;
        ctl.pass(&d1, &halfway, &correction()).unwrap();
        ctl.device.unreadable = false;
        assert_eq!(ctl.device.on(&d1.gdi_name), &halfway);
        assert_eq!(ctl.applied(&d1.id), Some(&halfway));
        // It is ours to take off again, like any ramp written here.
        assert!(ctl.owes_identity());
        ctl.set(&d1, None).unwrap();
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());

        // A step that fails leaves the display to be put right, as a failed `set` does.
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.reject_writes = true;
        assert!(ctl.pass(&d1, &halfway, &correction()).is_err());
        assert_eq!(ctl.applied(&d1.id), None);
        assert!(ctl.owes_identity());
        ctl.device.reject_writes = false;
        assert!(ctl.release_all().is_empty());
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn says_whether_a_display_shows_a_ramp_whoever_wrote_it() {
        let (mut ctl, d1) = (controller(), display(1));
        assert!(!ctl.shows(&d1, &correction()), "identity");
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        assert!(ctl.shows(&d1, &correction()), "written by an earlier run");
        assert!(!ctl.shows(&d1, &theirs()));
        ctl.device.unreadable = true;
        assert!(!ctl.shows(&d1, &correction()), "a display that cannot be read");
        assert_eq!(ctl.device.writes.len(), 0);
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
    fn a_leftover_that_could_not_be_read_is_looked_at_again_at_the_checks() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.failed_reads = 1;
        assert!(matches!(ctl.release_if_ours(&d1), Err(RampError::Read(_))));
        ctl.verify_and_restore(at(0));
        assert!(ctl.device.on(&d1.gdi_name).is_identity(), "cleared once it reads");
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_leftover_look_is_retried_with_a_growing_delay() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.unreadable = true;
        assert!(ctl.release_if_ours(&d1).is_err());
        ctl.device.unreadable = false;
        // The display goes on failing to read for three more looks: 1 s, 2 s and 4 s apart.
        ctl.device.failed_reads = 3;
        let mut looked_at = Vec::new();
        for second in 0..=10 {
            let failed = ctl.device.failed_reads;
            let writes = ctl.device.writes.len();
            ctl.verify_and_restore(at(second));
            if ctl.device.failed_reads < failed || ctl.device.writes.len() > writes {
                looked_at.push(second);
            }
        }
        assert_eq!(looked_at, [0, 1, 3, 7]);
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_leftover_look_is_not_kept_waiting_once_the_displays_settle() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.unreadable = true;
        assert!(ctl.release_if_ours(&d1).is_err());
        ctl.device.unreadable = false;
        // Looks at 0, 1 and 3 fail, and the next would wait until 7.
        ctl.device.failed_reads = 3;
        for second in 0..=3 {
            ctl.verify_and_restore(at(second));
        }
        ctl.restart_retries();
        ctl.verify_and_restore(at(4));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn a_leftover_look_that_finds_another_programs_ramp_leaves_it() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        ctl.device.failed_reads = 1;
        assert!(ctl.release_if_ours(&d1).is_err());
        for second in 0..=60 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.device.writes.len(), 0);
        assert_eq!(ctl.device.on(&d1.gdi_name), &theirs());
    }

    #[test]
    fn a_leftover_look_ends_with_a_new_ramp_or_the_display() {
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        for d in [&d1, &d2] {
            ctl.device.hardware.insert(d.gdi_name.clone(), correction());
        }
        ctl.device.unreadable = true;
        assert!(ctl.release_if_ours(&d1).is_err());
        assert!(ctl.release_if_ours(&d2).is_err());
        ctl.device.unreadable = false;
        // Display 1 is decided before the look: its correction is this run's now. Display 2 goes.
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.update_displays(std::slice::from_ref(&d1));
        let writes = ctl.device.writes.len();
        for second in 0..=60 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.device.writes.len(), writes);
        assert_eq!(ctl.device.on(&d1.gdi_name), &correction());
    }

    #[test]
    fn clearing_leftovers_releases_our_own_ramp_whatever_its_shape() {
        let (mut ctl, d1) = (controller(), display(1));
        let ours = GammaRamp::from_lut(&[0.0, 0.8]);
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
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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
        let second = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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
    fn a_reset_that_leaves_another_programs_ramp_is_done() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // Another program loaded its ramp, and the identity write is dropped: our correction is
        // off, and the other ramp is not ours to clear.
        ctl.device.hardware.insert(d1.gdi_name.clone(), theirs());
        ctl.device.ignore_writes = 1;
        ctl.set(&d1, None).unwrap();
        assert!(!ctl.is_releasing(&d1.id));
        assert_eq!(ctl.device.on(&d1.gdi_name), &theirs());
    }

    #[test]
    fn a_correction_left_by_ignored_resets_keeps_the_release_owed() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // The read-back after the identity write fails, then the display ignores identity for a
        // minute: however long that lasts, the correction it shows is ours, and the release is owed.
        ctl.device.failed_reads = 1;
        ctl.device.ignore_writes = usize::MAX;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Read(_))));
        for second in 1..=60 {
            ctl.verify_and_restore(at(second));
            assert!(ctl.is_releasing(&d1.id), "at {second} s");
        }
        ctl.device.ignore_writes = 0;
        ctl.verify_and_restore(at(61));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(!ctl.is_releasing(&d1.id));
    }

    /// Asks for identity on `d` as the tray does while a release is owed: a check, then `set` with
    /// `None` again, once a second from `from` to `to` (inclusive), until `set` succeeds. Returns
    /// the second it did.
    fn release_like_the_tray(
        ctl: &mut GammaController<FakeRamps>,
        d: &Display,
        from: u64,
        to: u64,
    ) -> Option<u64> {
        (from..=to).find(|&second| {
            ctl.verify_and_restore(at(second));
            ctl.set(d, None).is_ok()
        })
    }

    /// A driver that turns every ramp into the same flat one.
    fn flatten(_: &GammaRamp) -> GammaRamp {
        GammaRamp::uniform([0x8000; RAMP_SIZE])
    }

    #[test]
    fn a_release_ends_on_a_driver_that_transforms_identity_too() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.hardware.insert(d1.gdi_name.clone(), correction());
        ctl.device.transform = Some(flatten);
        // Identity reads back as the driver's own ramp, which is no correction of ours: the
        // correction is off.
        ctl.set(&d1, None).unwrap();
        assert!(!ctl.owes_identity());
        let writes = ctl.device.writes.len();
        ctl.verify_and_restore(at(0));
        assert_eq!(ctl.device.writes.len(), writes, "done");
    }

    #[test]
    fn a_release_on_a_transforming_driver_ends_while_the_caller_keeps_asking() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(flatten);
        let ended = release_like_the_tray(&mut ctl, &d1, 0, 60);
        assert_eq!(ended, Some(0), "writes={}", ctl.device.writes.len());
        // Asking again once it has ended ends at once again.
        for second in 1..=10 {
            ctl.verify_and_restore(at(second));
            assert!(ctl.set(&d1, None).is_ok(), "at {second} s");
        }
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_display_on_a_transforming_driver_is_released_every_time_it_is_corrected() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(flatten);
        for start in [0, 100, 200] {
            ctl.set(&d1, Some(&correction())).unwrap();
            for second in start..start + 20 {
                ctl.verify_and_restore(at(second));
            }
            assert_eq!(release_like_the_tray(&mut ctl, &d1, start + 20, start + 80), Some(start + 20));
            assert!(!ctl.owes_identity(), "from {start} s");
        }
    }

    #[test]
    fn a_driver_found_to_transform_ramps_is_not_verified_again_when_corrected_anew() {
        // An HDR game comes and goes: the correction goes off and on again, on a driver already
        // found to transform ramps.
        let (mut ctl, d1) = (controller(), display(1));
        ctl.device.transform = Some(flatten);
        ctl.set(&d1, Some(&correction())).unwrap();
        for second in 0..20 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false));
        ctl.set(&d1, None).unwrap();
        ctl.set(&d1, Some(&correction())).unwrap();
        assert_eq!(ctl.is_verifiable(&d1.id), Some(false), "the verdict outlives the release");
        assert_eq!(ctl.applied(&d1.id), Some(&correction()));
        let writes = ctl.device.writes.len();
        for second in 100..120 {
            ctl.verify_and_restore(at(second));
        }
        assert_eq!(ctl.device.writes.len(), writes, "no rewrites that can never match");

        // A display renamed by the topology may sit behind another driver path: verified again.
        let renamed = Display { gdi_name: r"\\.\DISPLAY7".to_owned(), ..d1.clone() };
        ctl.update_displays(std::slice::from_ref(&renamed));
        ctl.set(&renamed, None).unwrap();
        ctl.set(&renamed, Some(&correction())).unwrap();
        assert_eq!(ctl.is_verifiable(&d1.id), Some(true));
    }

    #[test]
    fn a_release_on_a_display_that_never_reads_back_ends() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.unreadable = true;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Read(_))));
        // No check reads it from 1 s on. Identity is written at each, and the check TRANSFORM_SPAN
        // after the first takes them on trust.
        let ended = (1..=60).find(|&second| {
            ctl.verify_and_restore(at(second));
            !ctl.is_releasing(&d1.id)
        });
        assert_eq!(ended, Some(11), "writes={}", ctl.device.writes.len());
        assert!(!ctl.owes_identity());
        let writes = ctl.device.writes.len();
        ctl.verify_and_restore(at(12));
        assert_eq!(ctl.device.writes.len(), writes, "done");
    }

    #[test]
    fn a_release_on_a_display_that_never_reads_back_ends_while_the_caller_keeps_asking() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.unreadable = true;
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Read(_))));
        // Asking again carries on the same release rather than starting the span over.
        assert_eq!(release_like_the_tray(&mut ctl, &d1, 1, 60), Some(11));
        // Once it has ended, nothing of ours is known on the display, so asking again ends at once.
        for second in 12..=20 {
            ctl.verify_and_restore(at(second));
            assert!(ctl.set(&d1, None).is_ok(), "at {second} s");
        }
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn a_readback_that_works_again_starts_the_unread_span_over() {
        let (mut ctl, d1) = (controller(), display(1));
        ctl.set(&d1, Some(&correction())).unwrap();
        // The display ignores identity until 9 s and takes it after, but only the check at 9 s can
        // read it back: that one sees the correction still on.
        ctl.device.ignore_writes = 10;
        ctl.device.unreadable = true;
        assert!(ctl.set(&d1, None).is_err());
        let ended = (1..=60).find(|&second| {
            ctl.device.unreadable = second != 9;
            ctl.verify_and_restore(at(second));
            !ctl.is_releasing(&d1.id)
        });
        assert_eq!(ended, Some(20), "the span starts over at 10 s");
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
    }

    #[test]
    fn a_stuck_release_remembers_the_correction_it_found() {
        let (mut ctl, d1) = (controller(), display(1));
        let first = correction();
        let second = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
        ctl.set(&d1, Some(&first)).unwrap();
        // The change to 2.4 is ignored, and so is every identity write after it, for a minute.
        ctl.device.ignore_writes = usize::MAX;
        ctl.set(&d1, Some(&second)).unwrap();
        assert!(matches!(ctl.set(&d1, None), Err(RampError::Ignored(_))));
        // 2.2 is not the ramp the display was guarded with. Telling that it is a correction is
        // costly, so the release remembers it and compares later read-backs with it.
        assert_eq!(ctl.releasing[&d1.id].ours.as_ref(), Some(&first));
        let writes = ctl.device.writes.len();
        assert_eq!(release_like_the_tray(&mut ctl, &d1, 1, 60), None);
        assert_eq!(ctl.device.writes.len() - writes, 120, "one write at each check and each set");
        assert_eq!(ctl.releasing[&d1.id].ours.as_ref(), Some(&first));

        ctl.device.ignore_writes = 0;
        ctl.verify_and_restore(at(61));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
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
    fn releasing_everything_also_clears_a_correction_an_earlier_run_left() {
        // A run that was killed left its correction on display 1, another program's ramp is on
        // display 2, and display 3, not one of those given, shows a correction too. This controller
        // has written nothing, so it owes nothing.
        let (mut ctl, d1, d2, d3) = (controller(), display(1), display(2), display(3));
        for (d, ramp) in [(&d1, correction()), (&d2, theirs()), (&d3, correction())] {
            ctl.device.hardware.insert(d.gdi_name.clone(), ramp);
        }
        assert!(!ctl.owes_identity());
        assert!(ctl.release_all_and_leftovers([&d1, &d2]).is_empty());
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert_eq!(ctl.device.on(&d2.gdi_name), &theirs());
        assert_eq!(ctl.device.on(&d3.gdi_name), &correction());
        assert!(!ctl.owes_identity());
    }

    #[test]
    fn releasing_everything_reports_each_display_once_and_retries_what_did_not_take() {
        // Display 1 has this run's correction, display 2 one an earlier run left. Both identity
        // writes are ignored.
        let (mut ctl, d1, d2) = (controller(), display(1), display(2));
        ctl.set(&d1, Some(&correction())).unwrap();
        ctl.device.hardware.insert(d2.gdi_name.clone(), correction());
        ctl.device.ignore_writes = 2;
        let mut failed: Vec<DisplayId> =
            ctl.release_all_and_leftovers([&d1, &d2]).into_iter().map(|(id, _)| id).collect();
        failed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(failed, [d1.id.clone(), d2.id.clone()]);
        assert!(ctl.is_releasing(&d1.id) && ctl.is_releasing(&d2.id));

        ctl.verify_and_restore(at(0));
        assert!(ctl.device.on(&d1.gdi_name).is_identity());
        assert!(ctl.device.on(&d2.gdi_name).is_identity());
        assert!(!ctl.owes_identity());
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
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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
        let other = GammaRamp::hdr_correction(GammaTarget::Gamma24, 203.0);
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
