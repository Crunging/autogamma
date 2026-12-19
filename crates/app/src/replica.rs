//! The decision side's mirror of the hub's presentation state, and what each process decodes.
//!
//! Fed by a hub subscription, in-process (probe) or over the service pipe (tray). It also does what the
//! service cannot from session 0: tie DWM window links to the process that owns the window, and drop
//! links whose window is gone.

use std::time::Duration;

use autogamma_core::protocol::ServerMessage;
use autogamma_core::state::{DwmWindowLink, Effect};
use autogamma_core::video::VideoActivity;
use autogamma_core::{Hwnd, MonoTime, Observation, Pid, PresentationState};

use crate::pump::SURFACE_MAX_AGE;

#[derive(Debug, Default)]
pub struct Replica {
    state: PresentationState,
    /// Kept into each snapshot only for the processes whose HDR page is still there
    /// ([`VideoActivity::carry_over`]): a paused HDR video decodes nothing that would say so again.
    video: VideoActivity,
    synced: bool,
    /// See [`Self::snapshots`].
    snapshots: u64,
    /// See [`Self::process_changes`].
    process_changes: u64,
}

impl Replica {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one message. Returns whether decisions may have changed (worth a tick).
    pub fn apply(&mut self, message: ServerMessage, owner_of: impl Fn(Hwnd) -> Option<Pid>) -> bool {
        match message {
            ServerMessage::Hello { .. } | ServerMessage::Health(_) => false,
            ServerMessage::Snapshot(state) => {
                self.video.carry_over(&self.state, &state);
                self.state = *state;
                self.synced = true;
                self.snapshots += 1;
                self.process_changes += 1;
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
                if self.tells_of_a_process_change(&stamped.observation) {
                    self.process_changes += 1;
                }
                let effect = self.state.apply(&stamped);
                self.video.observe(&self.state, &stamped);
                if let Observation::DwmWindowFlip { hwnd, .. } = stamped.observation
                    && self.state.window_link(hwnd).is_some_and(|l| l.owner.is_none())
                    && let Some(pid) = owner_of(hwnd)
                {
                    self.state.annotate_window_owner(hwnd, pid);
                }
                effect == Effect::Changed
            }
            ServerMessage::Video(report) => self.video.decoded(&self.state, report),
        }
    }

    /// Whether `observation` may come from a process that started after the desktop last listed the
    /// processes, or end one it listed: a process start or exit, or a swapchain created or seen for the
    /// first time. The service forwards starts and exits only of processes it holds swapchains of, so a
    /// new swapchain is the first sign of a new presenting process (a browser's GPU process restarted
    /// under a new id, say).
    fn tells_of_a_process_change(&self, observation: &Observation) -> bool {
        match *observation {
            Observation::ProcessStarted { .. }
            | Observation::ProcessExited { .. }
            | Observation::SwapChainCreated { .. } => true,
            Observation::ColorSpaceSet { key, .. } | Observation::Presented { key } => {
                self.state.swapchain(key).is_none()
            }
            _ => false,
        }
    }

    /// Drops window links whose window is gone or now belongs to another process (handle recycled):
    /// DWM's next flip of the new window recreates the link with the right owner.
    pub fn prune(&mut self, now: MonoTime, mut window_alive: impl FnMut(&DwmWindowLink) -> bool) {
        self.state.prune(now, SURFACE_MAX_AGE, |link| window_alive(link));
        self.video.prune(now);
    }

    /// Marks the replica out of sync, e.g. when the connection to the service drops. What it knew stays
    /// until the next snapshot replaces the state, which keeps only the video evidence that still applies.
    pub fn reset(&mut self) {
        self.synced = false;
    }

    /// How many snapshots have replaced the state, counted across resets: a reader that sees the count
    /// change knows every swapchain it knew of was replaced, even if it never saw the replica unsynced.
    #[must_use]
    pub const fn snapshots(&self) -> u64 {
        self.snapshots
    }

    /// How many messages may have changed which processes are running, as far as deciding goes: every
    /// snapshot, process start and exit, and swapchain created or first seen. A reader that sees the
    /// count change knows a process list taken before may be missing a process that presents, or name
    /// one that has gone (see [`crate::desktop::Win32Desktop::follow_replica`]).
    #[must_use]
    pub const fn process_changes(&self) -> u64 {
        self.process_changes
    }

    #[must_use]
    pub const fn state(&self) -> &PresentationState {
        &self.state
    }

    #[must_use]
    pub const fn video(&self) -> &VideoActivity {
        &self.video
    }

    /// Whether a snapshot arrived since the last reset.
    #[must_use]
    pub const fn synced(&self) -> bool {
        self.synced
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
    use autogamma_core::compact::Compactor;
    use autogamma_core::video::{VideoDecoded, VideoDepth};
    use autogamma_core::{ColorSpace, Format, Stamped, SurfaceLuid, SwapChainDesc, SwapChainKey};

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
        let (mut service, mut compactor) = (PresentationState::new(), Compactor::new());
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
    fn hdr_video_starting_is_worth_a_tick_and_lasts_into_a_snapshot_only_with_its_page() {
        let key = SwapChainKey::new(20, 0xA);
        let desc = SwapChainDesc { format: Format::R16G16B16A16_FLOAT, ..SwapChainDesc::UNKNOWN };
        let page = ServerMessage::Event(Stamped::new(
            T,
            Observation::SwapChainCreated { key, desc, rundown: false },
        ));
        let decoded = |secs, depth| {
            ServerMessage::Video(VideoDecoded { time: T + Duration::from_secs(secs), pid: Pid(20), depth })
        };
        let mut replica = Replica::new();
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        replica.apply(page, |_| None);
        assert!(!replica.apply(decoded(1, VideoDepth::EightBit), |_| None), "8-bit video is not HDR");
        assert!(replica.apply(decoded(1, VideoDepth::PossiblyHdr), |_| None));
        assert!(!replica.apply(decoded(2, VideoDepth::PossiblyHdr), |_| None), "already showing it");
        let later = T + Duration::from_secs(600);
        assert!(replica.video().shows_hdr_video(Pid(20), later), "paused, the page still there");
        replica.prune(later, |_| true);
        assert!(replica.video().shows_hdr_video(Pid(20), later));
        // The link drops and comes back to a snapshot with the same page, then to one without it.
        let same = replica.state().clone();
        replica.reset();
        replica.apply(ServerMessage::Snapshot(Box::new(same)), |_| None);
        assert!(replica.video().shows_hdr_video(Pid(20), later));
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        assert!(replica.video().process(Pid(20)).is_none());
    }

    #[test]
    fn process_changes_count_what_may_start_or_end_a_presenting_process() {
        let key = SwapChainKey::new(20, 0xA);
        let event = |observation| ServerMessage::Event(Stamped::new(T, observation));
        let mut replica = Replica::new();
        replica.apply(ServerMessage::Snapshot(Box::default()), |_| None);
        assert_eq!(replica.process_changes(), 1, "a snapshot");
        // The first present of a swapchain the replica never saw created, then its repeats.
        replica.apply(event(Observation::Presented { key }), |_| None);
        assert_eq!(replica.process_changes(), 2);
        for _ in 0..10 {
            replica.apply(event(Observation::Presented { key }), |_| None);
            replica.apply(event(Observation::ColorSpaceSet { key, color_space: ColorSpace(12) }), |_| None);
            replica.apply(flip(0x10), |_| Some(Pid(20)));
        }
        assert_eq!(replica.process_changes(), 2, "nothing about which processes run");
        let desc = SwapChainDesc::UNKNOWN;
        let other = SwapChainKey::new(21, 0xB);
        replica.apply(event(Observation::SwapChainCreated { key: other, desc, rundown: false }), |_| None);
        replica.apply(event(Observation::ProcessExited { pid: Pid(20) }), |_| None);
        replica.apply(event(Observation::ProcessStarted { pid: Pid(22), parent: Pid(21) }), |_| None);
        assert_eq!(replica.process_changes(), 5);
        replica.apply(event(Observation::SwapChainDestroyed { key: other }), |_| None);
        assert_eq!(replica.process_changes(), 5);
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
