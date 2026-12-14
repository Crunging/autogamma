//! The decision side's mirror of the hub's presentation state.
//!
//! Fed by a hub subscription, in-process (probe) or over the service pipe (tray). It also does what the
//! service cannot from session 0: tie DWM window links to the process that owns the window, and drop
//! links whose window is gone.

use std::time::Duration;

use autogamma_core::protocol::{Health, ServerMessage};
use autogamma_core::state::{DwmWindowLink, Effect};
use autogamma_core::{Hwnd, MonoTime, Observation, Pid, PresentationState};

use crate::pump::SURFACE_MAX_AGE;

#[derive(Debug, Default)]
pub struct Replica {
    state: PresentationState,
    health: Health,
    synced: bool,
    service_version: Option<String>,
    /// See [`Self::snapshots`].
    snapshots: u64,
}

impl Replica {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one message. Returns whether decisions may have changed (worth a tick).
    pub fn apply(&mut self, message: ServerMessage, owner_of: impl Fn(Hwnd) -> Option<Pid>) -> bool {
        match message {
            ServerMessage::Hello { service_version, .. } => {
                self.service_version = Some(service_version);
                false
            }
            ServerMessage::Snapshot(state) => {
                self.state = *state;
                self.synced = true;
                self.snapshots += 1;
                let unowned: Vec<Hwnd> =
                    self.state.window_links().filter(|l| l.owner.is_none()).map(|l| l.hwnd).collect();
                for hwnd in unowned {
                    if let Some(pid) = owner_of(hwnd) {
                        self.state.annotate_window_owner(hwnd, pid);
                    }
                }
                true
            }
            ServerMessage::Event(stamped) => {
                let effect = self.state.apply(&stamped);
                if let Observation::DwmWindowFlip { hwnd, .. } = stamped.observation
                    && self.state.window_link(hwnd).is_some_and(|l| l.owner.is_none())
                    && let Some(pid) = owner_of(hwnd)
                {
                    self.state.annotate_window_owner(hwnd, pid);
                }
                effect == Effect::Changed
            }
            ServerMessage::Health(health) => {
                self.health = health;
                false
            }
        }
    }

    /// Drops window links whose window is gone or now belongs to another process (handle recycled):
    /// DWM's next flip of the new window recreates the link with the right owner.
    pub fn prune(&mut self, now: MonoTime, mut window_alive: impl FnMut(&DwmWindowLink) -> bool) {
        self.state.prune(now, SURFACE_MAX_AGE, |link| window_alive(link));
    }

    /// Forgets everything but [`Self::snapshots`], e.g. when the connection to the service drops.
    pub fn reset(&mut self) {
        *self = Self { snapshots: self.snapshots, ..Self::default() };
    }

    /// How many snapshots have replaced the state, counted across resets: a reader that sees the count
    /// change knows every swapchain it knew of was replaced, even if it never saw the replica unsynced.
    #[must_use]
    pub const fn snapshots(&self) -> u64 {
        self.snapshots
    }

    #[must_use]
    pub const fn state(&self) -> &PresentationState {
        &self.state
    }

    #[must_use]
    pub const fn health(&self) -> Health {
        self.health
    }

    /// Whether a snapshot arrived since the last reset.
    #[must_use]
    pub const fn synced(&self) -> bool {
        self.synced
    }

    #[must_use]
    pub fn service_version(&self) -> Option<&str> {
        self.service_version.as_deref()
    }
}

/// The live-desktop rule for [`Replica::prune`].
#[must_use]
pub fn live_window(link: &DwmWindowLink) -> bool {
    match link.owner {
        Some(owner) => crate::desktop::window_owner(link.hwnd) == Some(owner),
        None => crate::desktop::window_exists(link.hwnd),
    }
}

/// How often the replica should be pruned.
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use autogamma_core::compact::{Compactor, CompactorConfig};
    use autogamma_core::{Stamped, SurfaceLuid, SwapChainKey};

    use super::*;

    const T: MonoTime = MonoTime::from_ticks(1_000_000_000);

    fn flip(hwnd: u64) -> ServerMessage {
        ServerMessage::Event(Stamped::new(
            T,
            Observation::DwmWindowFlip { hwnd: Hwnd(hwnd), surface: SurfaceLuid(7) },
        ))
    }

    #[test]
    fn links_are_annotated_with_their_owner_once() {
        let mut replica = Replica::new();
        assert!(replica.apply(ServerMessage::Snapshot(Box::default()), |_| None));
        assert!(replica.synced());
        assert!(replica.apply(flip(0x10), |_| Some(Pid(42))));
        assert!(!replica.apply(flip(0x10), |_| Some(Pid(99))), "a repeat flip is a refresh");
        assert_eq!(replica.state().window_link(Hwnd(0x10)).unwrap().owner, Some(Pid(42)));
    }

    #[test]
    fn snapshot_links_get_owners_and_prune_drops_recycled_handles() {
        let mut hub_side = PresentationState::new();
        if let ServerMessage::Event(s) = flip(0x10) {
            hub_side.apply(&s);
        }
        let mut replica = Replica::new();
        replica.apply(ServerMessage::Snapshot(Box::new(hub_side)), |_| Some(Pid(42)));
        assert_eq!(replica.state().window_link(Hwnd(0x10)).unwrap().owner, Some(Pid(42)));

        // The handle now belongs to pid 7.
        replica.prune(T, |link| link.owner == Some(Pid(7)));
        assert!(replica.state().window_link(Hwnd(0x10)).is_none());
    }

    /// Feeds one swapchain's presents through the service's state and compactor into a replica, and
    /// returns when the replica asked for a tick.
    fn ticks_for_presents(times: impl IntoIterator<Item = MonoTime>) -> Vec<MonoTime> {
        let key = SwapChainKey::new(10, 0xA);
        let (mut service, mut compactor) =
            (PresentationState::new(), Compactor::new(CompactorConfig::default()));
        let mut replica = Replica::new();
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        times
            .into_iter()
            .filter(|&t| {
                let stamped = Stamped::new(t, Observation::Presented { key });
                let effect = service.apply(&stamped);
                compactor.admit(&stamped, effect) && replica.apply(ServerMessage::Event(stamped), |_| None)
            })
            .collect()
    }

    #[test]
    fn a_swapchain_presenting_again_after_going_idle_is_worth_a_tick() {
        let ms = |ms: u64| T + Duration::from_millis(ms);
        // A video plays at 60 fps for 2 s, pauses for 5 s, then plays again.
        let frames = (0..120).chain(420..540).map(|frame| ms(frame * 1000 / 60));
        assert_eq!(ticks_for_presents(frames), vec![ms(0), ms(7000)]);
        // Firefox presents a covered, playing video about once a second.
        let covered = (0..30).map(|s| ms(s * 1000 + s % 3 * 50));
        assert_eq!(ticks_for_presents(covered), vec![ms(0)]);
    }

    #[test]
    fn snapshots_are_counted_across_resets() {
        let mut replica = Replica::new();
        assert_eq!(replica.snapshots(), 0);
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        replica.reset();
        assert!(!replica.synced());
        assert_eq!(replica.snapshots(), 1);
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        assert_eq!(replica.snapshots(), 2);
    }
}
