//! The tray's connection to the service: a background thread that keeps the replica in sync and
//! pokes the UI thread when something changed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use autogamma_core::protocol::ProtocolError;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::desktop::window_owner;
use crate::install::{ServiceAvailability, service_availability};
use crate::pipe::{Link, LinkError};
use crate::replica::Replica;

/// The service sends health every few seconds however quiet the desktop is, so this much silence on
/// an open connection means it hung.
pub(super) const SILENCE_LIMIT: Duration = Duration::from_secs(20);
/// The tray checks for silence every second. A check this long after the one before means the tray
/// did not run in between, so it could not have heard the service either: the PC slept (on Windows
/// `Instant` counts the time asleep), or Windows suspended the tray.
const CHECK_GAP: Duration = Duration::from_secs(5);
/// How soon to try again when the service has no pipe yet because it is starting: it opens the pipe
/// once its ETW session runs, a second or few after it starts.
const RETRY_STARTING: Duration = Duration::from_millis(200);
/// How soon to try again when the service is stopped, not installed, or cannot be asked.
const RETRY_NOT_RUNNING: Duration = Duration::from_secs(2);

/// Where the connection stands, for the icon, tooltip and menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkStatus {
    Connecting,
    Connected { service_version: String },
    NotInstalled,
    NotRunning,
    Failed(String),
}

impl LinkStatus {
    #[must_use]
    pub(super) const fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

/// State shared between the link thread and the UI thread.
#[derive(Debug)]
pub(super) struct Shared {
    replica: Mutex<Replica>,
    status: Mutex<LinkStatus>,
    /// Set while a state notification is queued, so a burst of events posts one message.
    state_posted: AtomicBool,
    /// When the service was last heard from, or a connection attempt began. `None` between attempts.
    heard: Mutex<Option<Instant>>,
    /// When [`Self::gone_silent`] last ran.
    checked: Mutex<Option<Instant>>,
}

impl Shared {
    #[must_use]
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            replica: Mutex::new(Replica::new()),
            status: Mutex::new(LinkStatus::Connecting),
            state_posted: AtomicBool::new(false),
            heard: Mutex::new(None),
            checked: Mutex::new(None),
        })
    }

    pub(super) fn replica(&self) -> MutexGuard<'_, Replica> {
        self.replica.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub(super) fn status(&self) -> LinkStatus {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The UI thread calls this when it handles the state message, re-arming the next post.
    pub(super) fn state_seen(&self) {
        self.state_posted.store(false, Ordering::Release);
    }

    /// Whether an open connection (or an attempt) has gone [`SILENCE_LIMIT`] without a word. Each
    /// `true` restarts the count, so a hang is reported once per limit. A check [`CHECK_GAP`] or more
    /// after the one before restarts it too, and is never `true`: the time the tray did not run is no
    /// silence of the service's.
    pub(super) fn gone_silent(&self, now: Instant) -> bool {
        let last_check = self.checked.lock().unwrap_or_else(PoisonError::into_inner).replace(now);
        let away = last_check.is_some_and(|at| now.saturating_duration_since(at) >= CHECK_GAP);
        let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
        let silent = heard.is_some_and(|at| now.saturating_duration_since(at) > SILENCE_LIMIT);
        if silent || away {
            *heard = heard.map(|_| now);
        }
        silent && !away
    }

    fn set_heard(&self, at: Option<Instant>) {
        *self.heard.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }
}

/// Messages the link thread posts to the tray window.
#[derive(Clone, Copy, Debug)]
pub(super) struct Notify {
    /// The tray window's handle, as an exposed address (`HWND` is not `Send`).
    pub(super) hwnd: usize,
    pub(super) state_changed: u32,
    pub(super) status_changed: u32,
}

impl Notify {
    /// Whether the message was posted.
    fn post(self, message: u32) -> bool {
        let hwnd = HWND(std::ptr::with_exposed_provenance_mut(self.hwnd));
        // SAFETY: PostMessageW is thread-safe; a stale window just makes it fail.
        unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }.is_ok()
    }
}

/// Starts the link thread. It runs for the life of the process. Cancelling its synchronous I/O (when
/// [`Shared::gone_silent`]) drops the connection, and it reconnects.
pub(super) fn spawn(shared: Arc<Shared>, notify: Notify) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("service-link".into()).spawn(move || run(&shared, notify))
}

fn run(shared: &Shared, notify: Notify) {
    let mut backoff = Duration::from_millis(500);
    loop {
        // A connection attempt that hangs counts as silence too.
        shared.set_heard(Some(Instant::now()));
        let connected = Link::connect();
        if connected.is_err() {
            shared.set_heard(None);
        }
        match connected {
            Ok(mut link) => {
                backoff = Duration::from_millis(500);
                tracing::info!(service = %link.service_version, "connected to the service");
                set_status(
                    shared,
                    notify,
                    LinkStatus::Connected { service_version: link.service_version.clone() },
                );
                let ended = pump(shared, notify, &mut link);
                shared.set_heard(None);
                tracing::warn!("service connection lost: {ended}");
                shared.replica().reset();
                set_status(shared, notify, LinkStatus::Connecting);
                notify.post(notify.state_changed);
            }
            Err(LinkError::NotRunning) => {
                let (status, retry) = not_running(service_availability().ok());
                set_status(shared, notify, status);
                std::thread::sleep(retry);
                continue;
            }
            Err(e) => {
                tracing::warn!("connecting to the service: {e}");
                set_status(shared, notify, LinkStatus::Failed(e.to_string()));
            }
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// What to show, and how soon to try again, when the service has no pipe open and the service
/// manager says it is `availability` (`None`: it could not be asked).
fn not_running(availability: Option<ServiceAvailability>) -> (LinkStatus, Duration) {
    match availability {
        Some(ServiceAvailability::Starting) => (LinkStatus::Connecting, RETRY_STARTING),
        Some(ServiceAvailability::NotInstalled) => (LinkStatus::NotInstalled, RETRY_NOT_RUNNING),
        _ => (LinkStatus::NotRunning, RETRY_NOT_RUNNING),
    }
}

/// Applies messages until the connection ends; returns why.
fn pump(shared: &Shared, notify: Notify, link: &mut Link) -> ProtocolError {
    loop {
        let message = match link.receive() {
            Ok(message) => message,
            Err(e) => return e,
        };
        shared.set_heard(Some(Instant::now()));
        let changed = shared.replica().apply(message, window_owner);
        // Handling the message re-arms the next post; a message never posted could not.
        if changed && !shared.state_posted.swap(true, Ordering::AcqRel) && !notify.post(notify.state_changed)
        {
            shared.state_seen();
        }
    }
}

fn set_status(shared: &Shared, notify: Notify, status: LinkStatus) {
    let mut current = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
    if *current != status {
        *current = status;
        drop(current);
        notify.post(notify.status_changed);
    }
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use super::*;

    /// Checks once a second over `secs` after `start`, as the tray's heartbeat does, and returns the
    /// seconds at which the service counted as silent.
    fn silent_at(shared: &Shared, start: Instant, secs: RangeInclusive<u64>) -> Vec<u64> {
        secs.filter(|&s| shared.gone_silent(start + Duration::from_secs(s))).collect()
    }

    const NEVER: [u64; 0] = [];

    #[test]
    fn silence_counts_only_on_an_open_connection_and_is_reported_once_per_limit() {
        let shared = Shared::new();
        let start = Instant::now();
        assert_eq!(silent_at(&shared, start, 0..=60), NEVER, "not connected");

        shared.set_heard(Some(start + Duration::from_secs(60)));
        assert_eq!(silent_at(&shared, start, 61..=80), NEVER);
        // Each time silence is reported, the count starts over.
        assert_eq!(silent_at(&shared, start, 81..=110), [81, 102]);
    }

    #[test]
    fn a_starting_service_is_tried_again_soon() {
        assert_eq!(
            not_running(Some(ServiceAvailability::Starting)),
            (LinkStatus::Connecting, Duration::from_millis(200))
        );
        let slow = Duration::from_secs(2);
        assert_eq!(not_running(Some(ServiceAvailability::NotInstalled)), (LinkStatus::NotInstalled, slow));
        for availability in [
            Some(ServiceAvailability::Stopped),
            Some(ServiceAvailability::Stopping),
            Some(ServiceAvailability::Running),
            None,
        ] {
            assert_eq!(not_running(availability), (LinkStatus::NotRunning, slow), "{availability:?}");
        }
    }

    #[test]
    fn time_asleep_does_not_count_as_silence() {
        let start = Instant::now();
        // The service last spoke at 0 s; the PC sleeps from 5 s and wakes an hour later.
        let asleep = || {
            let shared = Shared::new();
            shared.set_heard(Some(start));
            assert_eq!(silent_at(&shared, start, 1..=5), NEVER);
            shared
        };
        // The first check after waking comes before the service's next word, and that is no hang.
        let shared = asleep();
        assert_eq!(silent_at(&shared, start, 3_605..=3_605), NEVER);
        shared.set_heard(Some(start + Duration::from_secs(3_606)));
        assert_eq!(silent_at(&shared, start, 3_606..=3_620), NEVER);
        // A service that stays silent after waking is still found out, a limit later.
        let shared = asleep();
        assert_eq!(silent_at(&shared, start, 3_605..=3_640), [3_626]);
    }
}
