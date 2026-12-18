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
}

impl Shared {
    #[must_use]
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            replica: Mutex::new(Replica::new()),
            status: Mutex::new(LinkStatus::Connecting),
            state_posted: AtomicBool::new(false),
            heard: Mutex::new(None),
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
    /// `true` restarts the count, so a hang is reported once per limit.
    pub(super) fn gone_silent(&self, now: Instant) -> bool {
        let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
        let silent = heard.is_some_and(|at| now.saturating_duration_since(at) > SILENCE_LIMIT);
        if silent {
            *heard = Some(now);
        }
        silent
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
                let status = match service_availability() {
                    Ok(ServiceAvailability::NotInstalled) => LinkStatus::NotInstalled,
                    Ok(ServiceAvailability::Starting) => LinkStatus::Connecting,
                    _ => LinkStatus::NotRunning,
                };
                set_status(shared, notify, status);
                std::thread::sleep(Duration::from_secs(2));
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
    use super::*;

    #[test]
    fn silence_counts_only_on_an_open_connection_and_is_reported_once_per_limit() {
        let shared = Shared::new();
        let start = Instant::now();
        assert!(!shared.gone_silent(start + Duration::from_secs(60)), "not connected");

        shared.set_heard(Some(start));
        assert!(!shared.gone_silent(start + SILENCE_LIMIT));
        let late = start + SILENCE_LIMIT + Duration::from_secs(1);
        assert!(shared.gone_silent(late));
        assert!(!shared.gone_silent(late + Duration::from_secs(1)), "count restarted");
        assert!(shared.gone_silent(late + SILENCE_LIMIT + Duration::from_secs(1)));
    }
}
