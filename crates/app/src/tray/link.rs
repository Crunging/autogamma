//! The tray's connection to the service: a background thread that keeps the replica in sync and
//! pokes the UI thread when something changed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use autogamma_core::protocol::ProtocolError;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::desktop::window_owner;
use crate::install::{ServiceAvailability, service_availability};
use crate::pipe::{Link, LinkError};
use crate::replica::Replica;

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
}

impl Shared {
    #[must_use]
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            replica: Mutex::new(Replica::new()),
            status: Mutex::new(LinkStatus::Connecting),
            state_posted: AtomicBool::new(false),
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
    fn post(self, message: u32) {
        let hwnd = HWND(std::ptr::with_exposed_provenance_mut(self.hwnd));
        // SAFETY: PostMessageW is thread-safe; a stale window just makes it fail.
        let _ = unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) };
    }
}

/// Starts the link thread. It runs for the life of the process.
pub(super) fn spawn(shared: Arc<Shared>, notify: Notify) -> std::io::Result<()> {
    std::thread::Builder::new().name("service-link".into()).spawn(move || run(&shared, notify))?;
    Ok(())
}

fn run(shared: &Shared, notify: Notify) {
    let mut backoff = Duration::from_millis(500);
    loop {
        match Link::connect() {
            Ok(mut link) => {
                backoff = Duration::from_millis(500);
                tracing::info!(service = %link.service_version, "connected to the service");
                set_status(
                    shared,
                    notify,
                    LinkStatus::Connected { service_version: link.service_version.clone() },
                );
                let ended = pump(shared, notify, &mut link);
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
        let changed = shared.replica().apply(message, window_owner);
        if changed && !shared.state_posted.swap(true, Ordering::AcqRel) {
            notify.post(notify.state_changed);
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
